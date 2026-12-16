//! Daemon event loop.
//!
//! [`UlanziDaemon`] owns the connected [`crate::device::UlanziDevice`]s and
//! drives everything from a single `tokio::select!` loop:
//! - applies plugin commands (`SetImage`, `ClearImage`, `SetBrightness`);
//! - debounces and flushes staged icon changes to the device;
//! - keeps the small status window updated with time and system stats;
//! - forwards deduplicated button presses/releases as [`HardwareEvent`]s;
//! - handles display-mode cycling requested by the Screen Switch action.
//!
//! See `docs/architecture.md` for the full description.

use anyhow::Result;
use async_hid::AsyncHidRead;
use log::{debug, error, info, warn};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::signal;
use tokio::sync::mpsc;
use tokio::time::{interval, sleep_until};

use crate::config::Config;
use crate::config::WINDOW_MODE_CLEAR;
use crate::config::WINDOW_MODE_CLOCK;
use crate::config::WINDOW_MODE_STATUS;
use crate::device::{ButtonEvent, NUM_BUTTONS, UlanziDevice};
use crate::openaction_client::BridgeEvent;
use crate::system_monitor::SystemMonitor;

/// Debounce window after the last plugin command.
const DEBOUNCE_DELAY: Duration = Duration::from_millis(50);
/// Minimum spacing between two flush calls. Native per-button updates are
/// small, so this only needs to let the firmware apply the previous transfer.
const MIN_FLUSH_INTERVAL: Duration = Duration::from_millis(150);
/// Delay before retrying a failed flush; the device keeps its dirty buttons.
const FLUSH_RETRY_DELAY: Duration = Duration::from_millis(500);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(15);

/// Events emitted towards OpenDeck (via `main.rs`'s forwarder task).
#[derive(Debug, Clone)]
pub enum HardwareEvent {
    KeyDown { device_id: String, key_index: u8 },
    KeyUp { device_id: String, key_index: u8 },
    DeviceConnected { device_id: String },
}

/// Owns connected devices and runs the debounced main event loop.
pub struct UlanziDaemon {
    devices: HashMap<String, UlanziDevice>,
    config: Config,
    system_monitor: SystemMonitor,
    cpu_usage: u8,
    mem_usage: u8,
    gpu_usage: u8,
    plugin_cmd_rx: Option<mpsc::Receiver<BridgeEvent>>,
    hw_event_tx: Option<mpsc::Sender<HardwareEvent>>,
    device_input_rx: mpsc::Receiver<(String, ButtonEvent)>,
    device_input_tx: mpsc::Sender<(String, ButtonEvent)>,
    // Debouncing & rate limiting
    flush_deadline: Option<Instant>,
    last_flush_time: Option<Instant>,
    debounce_delay: Duration,
    min_flush_interval: Duration,
    // Cycle command channel
    cycle_rx: mpsc::Receiver<()>,
    // Last small-window frame sent (mode, cpu, mem, time, gpu).
    // The D200 flickers if it receives redundant frames too fast
    // (upstream 0.6.1), so the keep-alive skips unchanged frames.
    last_window: Option<(u8, u8, u8, String, u8)>,
    // Last forwarded state per button — suppresses duplicate press/release
    // reports (phantom re-triggers) without affecting genuine taps.
    pressed_state: [Option<bool>; NUM_BUTTONS],
}

impl UlanziDaemon {
    /// Create the daemon, connecting the first available device if present.
    pub async fn new(
        config: Config,
        plugin_cmd_rx: Option<mpsc::Receiver<BridgeEvent>>,
        hw_event_tx: Option<mpsc::Sender<HardwareEvent>>,
        cycle_rx: mpsc::Receiver<()>,
    ) -> Result<Self> {
        let (device_input_tx, device_input_rx) = mpsc::channel(100);
        let mut devices = HashMap::new();

        // Try to connect to the first available device
        match UlanziDevice::connect().await {
            Ok(device) => {
                devices.insert(device.get_id().to_string(), device);
            }
            Err(e) => {
                warn!("No devices found at startup: {}", e);
            }
        }

        let system_monitor = SystemMonitor::new();

        Ok(Self {
            devices,
            config,
            system_monitor,
            cpu_usage: 0,
            mem_usage: 0,
            gpu_usage: 0,
            plugin_cmd_rx,
            hw_event_tx,
            device_input_rx,
            device_input_tx,
            flush_deadline: None,
            last_flush_time: None,
            debounce_delay: DEBOUNCE_DELAY,
            min_flush_interval: MIN_FLUSH_INTERVAL,
            cycle_rx,
            last_window: None,
            pressed_state: [None; NUM_BUTTONS],
        })
    }

    /// Run until a shutdown signal is received.
    ///
    /// Performs initial device setup (clear layout, brightness, label style,
    /// startup status frame, device registration, reader tasks), drains
    /// already-queued plugin commands, then enters the main event loop.
    pub async fn run(mut self) -> Result<()> {
        info!("Ulanzi Daemon started (debounced flush)");

        // --- Initial device setup for all connected devices ---
        for device in self.devices.values_mut() {
            // 1. Clear the screen (all 14 buttons empty)
            if let Err(e) = device.clear_all_images().await {
                error!("Failed to clear buttons for {}: {}", device.get_id(), e);
            }

            // 2. Apply brightness and label style from config
            if let Err(e) = device.set_brightness(self.config.brightness).await {
                error!("Failed to set brightness for {}: {}", device.get_id(), e);
            }
            if let Ok(label_style) = serde_json::to_value(&self.config.label_style) {
                let _ = device.set_label_style(&label_style).await;
            }

            // 3. Start the small window with the current time
            let startup_time = chrono::Local::now().format("%H:%M:%S").to_string();
            let _ = device
                .set_small_window_data(self.config.display_mode, 0, 0, &startup_time, 0)
                .await;

            // 4. Notify plugins that a device is connected
            if let Some(ref tx) = self.hw_event_tx {
                let _ = tx
                    .send(HardwareEvent::DeviceConnected {
                        device_id: device.get_id().to_string(),
                    })
                    .await;
            }

            // 5. Spawn reader task for button events
            if let Some(mut reader) = device.take_reader() {
                let tx = self.device_input_tx.clone();
                let device_id = device.get_id().to_string();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match reader.read_input_report(&mut buf).await {
                            Ok(len) if len > 0 => {
                                let hex: String = buf[..len.min(24)]
                                    .iter()
                                    .map(|b| format!("{:02x} ", b))
                                    .collect();
                                match UlanziDevice::parse_report(&buf[..len]) {
                                    Some(event) => {
                                        crate::tlog!(
                                            "RAW {} {}| idx={} pressed={}",
                                            device_id,
                                            hex.trim_end(),
                                            event.index,
                                            event.pressed
                                        );
                                        if tx.send((device_id.clone(), event)).await.is_err() {
                                            break;
                                        }
                                    }
                                    None => {
                                        crate::tlog!(
                                            "RAW {} {}| (unhandled)",
                                            device_id,
                                            hex.trim_end()
                                        );
                                    }
                                }
                            }
                            Ok(_) => continue,
                            Err(e) => {
                                error!("Device {} read error: {}", device_id, e);
                                break;
                            }
                        }
                    }
                    info!("Reader task finished for {}", device_id);
                });
            }
        }

        // --- Drain any initial plugin commands that arrived before the main loop ---
        let mut initial_commands = Vec::new();
        if let Some(rx) = &mut self.plugin_cmd_rx {
            while let Ok(cmd) = rx.try_recv() {
                initial_commands.push(cmd);
            }
        }
        if !initial_commands.is_empty() {
            info!(
                "Processing {} initial plugin commands",
                initial_commands.len()
            );
            for cmd in initial_commands {
                self.handle_plugin_command(cmd).await;
            }
            // Schedule a flush after the initial batch
            self.schedule_flush();
        }

        // --- Timers and shutdown signal ---
        let mut keep_alive_interval = interval(Duration::from_millis(100));
        let mut system_monitor_interval =
            interval(Duration::from_millis(self.config.stats_interval_ms));

        let shutdown = async {
            #[cfg(unix)]
            {
                let mut sigint =
                    signal::unix::signal(signal::unix::SignalKind::interrupt()).unwrap();
                let mut sigterm =
                    signal::unix::signal(signal::unix::SignalKind::terminate()).unwrap();
                tokio::select! {
                    _ = sigint.recv() => info!("Received SIGINT, shutting down..."),
                    _ = sigterm.recv() => info!("Received SIGTERM, shutting down..."),
                }
            }
            #[cfg(windows)]
            {
                let _ = signal::ctrl_c().await;
                info!("Received Ctrl-C, shutting down...");
            }
        };
        tokio::pin!(shutdown);

        // --- Main event loop ---
        loop {
            // Copy the current deadline (if any) so the future doesn't borrow self.
            let deadline = self.flush_deadline;

            tokio::select! {
                _ = &mut shutdown => break,

                // Handle WebSocket commands from OpenDeck plugin
                Some(cmd) = async {
                    if let Some(rx) = &mut self.plugin_cmd_rx {
                        rx.recv().await
                    } else {
                        std::future::pending::<Option<BridgeEvent>>().await
                    }
                } => {
                    // Collect all pending commands
                    let mut commands = vec![cmd];
                    if let Some(rx) = &mut self.plugin_cmd_rx {
                        while let Ok(c) = rx.try_recv() {
                            commands.push(c);
                        }
                    }

                    for cmd in commands {
                        self.handle_plugin_command(cmd).await;
                    }
                    self.schedule_flush();
                }

                // Flush deadline reached (debounced)
                _ = async move {
                    if let Some(d) = deadline {
                        sleep_until(d.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if deadline.is_some() => {
                    self.perform_flush().await;
                }

                // Keep‑alive: update small window with current stats.
                // Send only when the frame actually changed (the clock ticks
                // ~1/s, stats ~1/s) — redundant 10/s writes make the
                // firmware display flicker.
                _ = keep_alive_interval.tick() => {
                    use chrono::Local;
                    let now = Local::now();
                    let time_str = now.format("%H:%M:%S").to_string();
                    let frame = (
                        self.config.display_mode,
                        self.cpu_usage,
                        self.mem_usage,
                        time_str,
                        self.gpu_usage,
                    );
                    if self.last_window.as_ref() == Some(&frame) {
                        continue;
                    }
                    let (mode, cpu, mem, time_s, gpu) = &frame;
                    for device in self.devices.values() {
                        if let Err(e) = device.set_small_window_data(
                            *mode,
                            *cpu,
                            *mem,
                            time_s,
                            *gpu,
                        ).await {
                            debug!("Failed to send keep-alive to {}: {}", device.get_id(), e);
                        }
                    }
                    self.last_window = Some(frame);
                }

                // Forward hardware button events to plugins
                Some((device_id, event)) = self.device_input_rx.recv() => {
                    self.handle_device_event(&device_id, event).await;
                }

                // Update system_monitor every `stats_interval_ms`
                _ = system_monitor_interval.tick() => {
                    let (cpu, mem, gpu) = self.system_monitor.get_metrics();
                    self.cpu_usage = cpu;
                    self.mem_usage = mem;
                    self.gpu_usage = gpu;
                }

                // Handle cycle command from action
                Some(()) = self.cycle_rx.recv() => {
                    self.cycle_small_window().await;
                }
            }
        }

        info!("Shutdown complete.");
        Ok(())
    }

    /// Schedule a flush after the debounce delay, respecting the minimum interval
    /// since the last flush.
    fn schedule_flush(&mut self) {
        let now = Instant::now();
        let mut deadline = now + self.debounce_delay;
        if let Some(last) = self.last_flush_time {
            let earliest = last + self.min_flush_interval;
            if deadline < earliest {
                deadline = earliest;
            }
        }
        self.flush_deadline = Some(deadline);
    }

    /// Perform the actual flush (send pending button changes to the device).
    /// Uses a timeout to avoid hanging, and logs errors without crashing.
    async fn perform_flush(&mut self) {
        self.flush_deadline = None;

        let started = Instant::now();
        crate::tlog!("FLUSH begin");

        // `UlanziDevice::flush` transfers only the buttons that changed (or a
        // full layout after connecting) and returns false when it is already
        // up to date, so an unchanged page costs no HID traffic at all.
        let flush_future = async {
            let mut transferred = false;
            for device in self.devices.values() {
                match device.flush().await {
                    Ok(did_work) => transferred |= did_work,
                    Err(e) => {
                        info!("Failed to flush device {}: {}", device.get_id(), e);
                        return (false, transferred);
                    }
                }
            }
            (true, transferred)
        };

        let (success, transferred) = match tokio::time::timeout(FLUSH_TIMEOUT, flush_future).await {
            Ok(result) => result,
            Err(_) => {
                info!("Flush timed out after 15 seconds – device may be stuck; will retry");
                (false, false)
            }
        };

        self.last_flush_time = Some(Instant::now());
        if success {
            if transferred {
                // A repaint can clobber the small window — force the keep-alive
                // to re-send the current frame within 100 ms.
                self.last_window = None;
                crate::tlog!("FLUSH done in {} ms", started.elapsed().as_millis());
            } else {
                crate::tlog!("FLUSH skipped (device already up to date)");
            }
        } else {
            // Keep the device's dirty set and try again shortly; a partial
            // transfer is replaced by the next complete one.
            self.flush_deadline = Some(Instant::now() + FLUSH_RETRY_DELAY);
            crate::tlog!(
                "FLUSH failed after {} ms -> retry in {} ms",
                started.elapsed().as_millis(),
                FLUSH_RETRY_DELAY.as_millis()
            );
        }
    }

    async fn handle_device_event(&mut self, device_id: &str, event: ButtonEvent) {
        debug!("Button event from {}: {:?}", device_id, event);
        // State dedup: the same edge twice in a row is a duplicate report
        // (real presses always alternate press/release).
        if self.pressed_state[event.index] == Some(event.pressed) {
            crate::tlog!(
                "DEDUP {} idx={} (already {})",
                device_id,
                event.index,
                if event.pressed { "pressed" } else { "released" }
            );
            return;
        }
        self.pressed_state[event.index] = Some(event.pressed);
        crate::tlog!(
            "HW {} idx={} {}",
            device_id,
            event.index,
            if event.pressed { "DOWN" } else { "UP" }
        );
        if let Some(ref tx) = self.hw_event_tx {
            let outbound = if event.pressed {
                HardwareEvent::KeyDown {
                    device_id: device_id.to_string(),
                    key_index: event.index as u8,
                }
            } else {
                HardwareEvent::KeyUp {
                    device_id: device_id.to_string(),
                    key_index: event.index as u8,
                }
            };
            if let Err(e) = tx.send(outbound).await {
                warn!("Failed to broadcast hardware event: {}", e);
            }
        }
    }

    async fn handle_plugin_command(&mut self, cmd: BridgeEvent) {
        match cmd {
            BridgeEvent::SetImage {
                device_id,
                position,
                image_base64,
            } => {
                let index = position as usize;
                // OpenDeck addresses a 5x3 grid (15 cells). The last cell is
                // the second half of the wide button and is rendered together
                // with index 13, so it carries no separate image.
                if index >= NUM_BUTTONS {
                    debug!(
                        "SetImage: ignoring wide-button cell {} on {}",
                        index, device_id
                    );
                    return;
                }
                let Some(dev) = self.devices.get_mut(&device_id) else {
                    warn!("SetImage: no connected device for {}", device_id);
                    return;
                };

                debug!("Setting image for button {} on {}", index, dev.get_id());
                match dev.set_button_image(index, &image_base64).await {
                    Ok(true) => {
                        crate::tlog!(
                            "CMD SetImage device={} position={} len={} (staged)",
                            dev.get_id(),
                            index,
                            image_base64.len()
                        );
                        debug!(
                            "SetImage: device={} position={} image_len={} (staged)",
                            dev.get_id(),
                            index,
                            image_base64.len()
                        );
                    }
                    Ok(false) => {
                        crate::tlog!("CMD SetImage position={} (unchanged, no flush)", index);
                        debug!("Image unchanged for button {}, skipping", index);
                    }
                    Err(e) => error!("Failed to set image: {}", e),
                }
            }
            BridgeEvent::ClearImage {
                device_id,
                position,
            } => {
                let index = position as usize;
                if index >= NUM_BUTTONS {
                    debug!(
                        "ClearImage: ignoring wide-button cell {} on {}",
                        index, device_id
                    );
                    return;
                }
                let Some(dev) = self.devices.get_mut(&device_id) else {
                    warn!("ClearImage: no connected device for {}", device_id);
                    return;
                };

                if dev.clear_button_image(index) {
                    crate::tlog!(
                        "CMD ClearImage device={} position={} (staged)",
                        dev.get_id(),
                        index
                    );
                    debug!(
                        "ClearImage: device={} position={} (staged)",
                        dev.get_id(),
                        index
                    );
                } else {
                    crate::tlog!(
                        "CMD ClearImage device={} position={} (already empty)",
                        dev.get_id(),
                        index
                    );
                }
            }
            BridgeEvent::SetBrightness {
                device_id,
                brightness,
            } => {
                let Some(dev) = self.devices.get_mut(&device_id) else {
                    warn!("SetBrightness: no connected device for {}", device_id);
                    return;
                };
                crate::tlog!("CMD SetBrightness={}", brightness);
                if let Err(e) = dev.set_brightness(brightness).await {
                    error!("Failed to set brightness: {}", e);
                }
            }
            BridgeEvent::DeviceConnected(_) | BridgeEvent::DeviceDisconnected(_) => {}
        }
    }

    /// Rotate `display_mode` (`status -> clock -> clear -> status`), save it,
    /// and push the new frame to every device (sent twice because the firmware
    /// renders one frame behind).
    async fn cycle_small_window(&mut self) {
        let current = self.config.display_mode;
        let new_mode = match current {
            WINDOW_MODE_STATUS => WINDOW_MODE_CLOCK, // Status -> Clock
            WINDOW_MODE_CLOCK => WINDOW_MODE_CLEAR,  // Clock -> Clear
            WINDOW_MODE_CLEAR => WINDOW_MODE_STATUS, // Clear -> Status
            _ => WINDOW_MODE_STATUS,
        };
        self.config.display_mode = new_mode;
        if let Err(e) = self.config.save() {
            warn!("Failed to save config: {}", e);
        }
        info!("Small‑window mode cycled: {:?} -> {:?}", current, new_mode);
        crate::tlog!("CYCLE mode {} -> {}", current, new_mode);

        // Convert to u8 for device command
        let mode_byte = new_mode;
        let now = chrono::Local::now();
        let time_str = now.format("%H:%M:%S").to_string();
        let frame = (
            mode_byte,
            self.cpu_usage,
            self.mem_usage,
            time_str,
            self.gpu_usage,
        );
        for device in self.devices.values() {
            if let Err(e) = device
                .set_small_window_data(frame.0, frame.1, frame.2, &frame.3, frame.4)
                .await
            {
                warn!("Failed to update small window after mode cycle: {}", e);
            }
        }
        // The firmware renders the small window one frame behind the last
        // received payload: a single mode-change frame still paints the
        // *previous* display until the next frame arrives (up to 1 s later
        // via keep-alive), which reads as a flash. Send the frame once more
        // after a short delay so the switch is applied within ~60 ms.
        tokio::time::sleep(Duration::from_millis(60)).await;
        for device in self.devices.values() {
            if let Err(e) = device
                .set_small_window_data(frame.0, frame.1, frame.2, &frame.3, frame.4)
                .await
            {
                warn!("Failed to re-send small window frame: {}", e);
            }
        }
        // Remember what we just sent so the keep-alive doesn't
        // immediately re-send the identical frame.
        self.last_window = Some(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    /// Build a daemon with no device and no plugin channel. The unused channel
    /// ends are dropped; tests exercise the handlers directly.
    fn test_daemon(hw_event_tx: Option<mpsc::Sender<HardwareEvent>>) -> UlanziDaemon {
        let (_input_tx, device_input_rx) = mpsc::channel(1);
        let (device_input_tx, _input_rx) = mpsc::channel(1);
        let (_cycle_tx, cycle_rx) = mpsc::channel(1);

        UlanziDaemon {
            devices: HashMap::new(),
            config: Config::default(),
            system_monitor: SystemMonitor::new(),
            cpu_usage: 0,
            mem_usage: 0,
            gpu_usage: 0,
            plugin_cmd_rx: None,
            hw_event_tx,
            device_input_rx,
            device_input_tx,
            flush_deadline: None,
            last_flush_time: None,
            debounce_delay: DEBOUNCE_DELAY,
            min_flush_interval: MIN_FLUSH_INTERVAL,
            cycle_rx,
            last_window: None,
            pressed_state: [None; NUM_BUTTONS],
        }
    }

    #[tokio::test]
    async fn test_handle_device_event_keydown() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let event = ButtonEvent {
            index: 5,
            pressed: true,
            state: 1,
        };
        daemon.handle_device_event("test_device", event).await;

        match hw_event_rx.recv().await.unwrap() {
            HardwareEvent::KeyDown {
                device_id,
                key_index,
            } => {
                assert_eq!(device_id, "test_device");
                assert_eq!(key_index, 5);
            }
            _ => panic!("Expected KeyDown event"),
        }
    }

    #[tokio::test]
    async fn test_handle_device_event_keyup() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let event = ButtonEvent {
            index: 3,
            pressed: false,
            state: 0,
        };
        daemon.handle_device_event("test_device", event).await;

        match hw_event_rx.recv().await.unwrap() {
            HardwareEvent::KeyUp {
                device_id,
                key_index,
            } => {
                assert_eq!(device_id, "test_device");
                assert_eq!(key_index, 3);
            }
            _ => panic!("Expected KeyUp event"),
        }
    }

    #[tokio::test]
    async fn test_duplicate_press_is_suppressed() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let press = ButtonEvent {
            index: 2,
            pressed: true,
            state: 1,
        };
        daemon.handle_device_event("test_device", press).await;
        daemon.handle_device_event("test_device", press).await;

        assert!(matches!(
            hw_event_rx.try_recv(),
            Ok(HardwareEvent::KeyDown { key_index: 2, .. })
        ));
        assert!(
            hw_event_rx.try_recv().is_err(),
            "duplicate press must be suppressed"
        );
    }

    #[test]
    fn test_schedule_flush_uses_debounce_and_min_interval() {
        let mut daemon = test_daemon(None);

        daemon.schedule_flush();
        let first = daemon.flush_deadline.expect("deadline scheduled");
        assert!(
            first >= Instant::now() + DEBOUNCE_DELAY - Duration::from_millis(10),
            "fresh flush should wait for the debounce window"
        );

        daemon.last_flush_time = Some(Instant::now());
        daemon.flush_deadline = None;
        daemon.schedule_flush();
        let second = daemon.flush_deadline.expect("deadline scheduled");
        assert!(
            second >= Instant::now() + MIN_FLUSH_INTERVAL - Duration::from_millis(10),
            "flush must respect the minimum interval since the last one"
        );
    }
}
