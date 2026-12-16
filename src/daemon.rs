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
/// Delay before re-sending a small-window mode-change frame (the firmware
/// renders one frame behind the last received payload).
const WINDOW_REPEAT_DELAY: Duration = Duration::from_millis(60);

/// Small-window frame: `(mode, cpu, mem, time, gpu)`.
type WindowFrame = (u8, u8, u8, String, u8);

/// Events emitted towards OpenDeck (via `main.rs`'s forwarder task).
#[derive(Debug, Clone)]
pub enum HardwareEvent {
    KeyDown { device_id: String, key_index: u8 },
    KeyUp { device_id: String, key_index: u8 },
    DeviceConnected { device_id: String },
    DeviceDisconnected { device_id: String },
}

/// Message from a device reader task to the daemon loop.
#[derive(Debug)]
enum DeviceInput {
    Button {
        device_id: String,
        event: ButtonEvent,
    },
    /// The reader task ended (read error or device unplug); the device handle
    /// must not stay registered as connected.
    ReaderEnded { device_id: String },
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
    device_input_rx: mpsc::Receiver<DeviceInput>,
    device_input_tx: mpsc::Sender<DeviceInput>,
    // Debouncing & rate limiting
    flush_deadline: Option<Instant>,
    last_flush_time: Option<Instant>,
    /// Earliest time a failed flush may be retried. `schedule_flush` never
    /// moves the deadline ahead of this, so unrelated plugin commands cannot
    /// hammer a failing device.
    flush_retry_deadline: Option<Instant>,
    debounce_delay: Duration,
    min_flush_interval: Duration,
    // Cycle command channel
    cycle_rx: mpsc::Receiver<()>,
    // Last small-window frame sent (mode, cpu, mem, time, gpu).
    // The D200 flickers if it receives redundant frames too fast
    // (upstream 0.6.1), so the keep-alive skips unchanged frames.
    last_window: Option<WindowFrame>,
    /// Second copy of a mode-change frame scheduled for after
    /// [`WINDOW_REPEAT_DELAY`]; sent from the event loop instead of sleeping
    /// with `&mut self`.
    pending_repeat: Option<(WindowFrame, Instant)>,
    // Last forwarded state per `(device_id, button)` — suppresses duplicate
    // press/release reports (phantom re-triggers) without mixing devices.
    pressed_state: HashMap<(String, usize), bool>,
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
            flush_retry_deadline: None,
            debounce_delay: DEBOUNCE_DELAY,
            min_flush_interval: MIN_FLUSH_INTERVAL,
            cycle_rx,
            last_window: None,
            pending_repeat: None,
            pressed_state: HashMap::new(),
        })
    }

    /// Run until a shutdown signal is received.
    ///
    /// Installs shutdown handling before device I/O, performs initial device
    /// setup (clear layout, brightness, label style, startup status frame,
    /// device registration, reader tasks), drains already-queued plugin
    /// commands, then enters the main event loop.
    pub async fn run(mut self) -> Result<()> {
        info!("Ulanzi Daemon started (debounced flush)");

        // Install shutdown handling before the initial device setup so a
        // stalled device cannot prevent SIGINT/Ctrl-C from stopping startup.
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        tokio::select! {
            _ = &mut shutdown => {
                info!("Shutdown requested during startup.");
                return Ok(());
            }
            setup = self.initial_setup() => setup?,
        }

        // --- Timers ---
        let mut keep_alive_interval = interval(Duration::from_millis(100));
        let mut system_monitor_interval =
            interval(Duration::from_millis(self.config.stats_interval_ms));

        // --- Main event loop ---
        loop {
            // Copy the current deadline (if any) so the future doesn't borrow self.
            let deadline = self.flush_deadline;
            let repeat_deadline = self.pending_repeat.as_ref().map(|(_, at)| *at);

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

                // Re-send the small-window frame after a mode cycle delay.
                _ = async move {
                    if let Some(d) = repeat_deadline {
                        sleep_until(d.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.send_pending_repeat().await;
                }

                // Keep‑alive: update small window with current stats.
                // Send only when the frame actually changed (the clock ticks
                // ~1/s, stats ~1/s) — redundant 10/s writes make the
                // firmware display flicker.
                _ = keep_alive_interval.tick() => {
                    self.send_keep_alive_frame().await;
                }

                // Forward hardware button events / reader failures
                Some(input) = self.device_input_rx.recv() => {
                    match input {
                        DeviceInput::Button { device_id, event } => {
                            self.handle_device_event(&device_id, event).await;
                        }
                        DeviceInput::ReaderEnded { device_id } => {
                            self.handle_reader_ended(&device_id);
                        }
                    }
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

    /// Initial device setup, startup status frame, registration, and reader
    /// task spawn. Cancellable by the caller's shutdown future.
    async fn initial_setup(&mut self) -> Result<()> {
        let startup_time = chrono::Local::now().format("%H:%M:%S").to_string();
        let startup_frame: WindowFrame = (self.config.display_mode, 0, 0, startup_time, 0);
        let mut flushed_any = false;
        let mut window_sent = false;

        for device in self.devices.values_mut() {
            // 1. Clear the screen (all 14 buttons empty)
            match device.clear_all_images().await {
                Ok(_) => flushed_any = true,
                Err(e) => error!("Failed to clear buttons for {}: {}", device.get_id(), e),
            }

            // 2. Apply brightness and label style from config
            if let Err(e) = device.set_brightness(self.config.brightness).await {
                error!("Failed to set brightness for {}: {}", device.get_id(), e);
            }
            if let Ok(label_style) = serde_json::to_value(&self.config.label_style) {
                let _ = device.set_label_style(&label_style).await;
            }

            // 3. Start the small window with the current time
            match device
                .set_small_window_data(
                    startup_frame.0,
                    startup_frame.1,
                    startup_frame.2,
                    &startup_frame.3,
                    startup_frame.4,
                )
                .await
            {
                Ok(()) => window_sent = true,
                Err(e) => {
                    warn!(
                        "Failed to send startup small-window frame to {}: {}",
                        device.get_id(),
                        e
                    );
                }
            }

            // 4. Notify plugins that a device is connected
            if let Some(ref tx) = self.hw_event_tx {
                let connected = HardwareEvent::DeviceConnected {
                    device_id: device.get_id().to_string(),
                };
                if let Err(e) = tx.try_send(connected) {
                    warn!(
                        "Failed to queue DeviceConnected for {}: {}",
                        device.get_id(),
                        e
                    );
                }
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
                                        let button = DeviceInput::Button {
                                            device_id: device_id.clone(),
                                            event,
                                        };
                                        if tx.send(button).await.is_err() {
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
                                let _ = tx
                                    .send(DeviceInput::ReaderEnded {
                                        device_id: device_id.clone(),
                                    })
                                    .await;
                                break;
                            }
                        }
                    }
                    info!("Reader task finished for {}", device_id);
                });
            }
        }

        if flushed_any {
            // The startup full layout counts as a flush for rate limiting so a
            // queued incremental update respects MIN_FLUSH_INTERVAL.
            self.last_flush_time = Some(Instant::now());
        }
        if window_sent {
            // Remember the startup frame so the first keep-alive tick does not
            // immediately resend the identical payload.
            self.last_window = Some(startup_frame);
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

        Ok(())
    }

    /// Schedule a flush after the debounce delay, respecting the minimum interval
    /// since the last flush and never moving ahead of a pending retry.
    fn schedule_flush(&mut self) {
        let now = Instant::now();
        let mut deadline = now + self.debounce_delay;
        if let Some(last) = self.last_flush_time {
            let earliest = last + self.min_flush_interval;
            if deadline < earliest {
                deadline = earliest;
            }
        }
        if let Some(retry) = self.flush_retry_deadline
            && deadline < retry
        {
            deadline = retry;
        }
        self.flush_deadline = Some(deadline);
    }

    /// Perform the actual flush (send pending button changes to the device).
    ///
    /// Every device is attempted even if a previous one failed. Each HID
    /// output report write is individually bounded in the device layer, so
    /// one stalled device cannot block the loop or cancel another device's
    /// transfer mid-write. Errors are logged and retried later.
    async fn perform_flush(&mut self) {
        self.flush_deadline = None;

        let started = Instant::now();
        crate::tlog!("FLUSH begin");

        // `UlanziDevice::flush` transfers only the buttons that changed (or a
        // full layout after connecting) and returns false when it is already
        // up to date, so an unchanged page costs no HID traffic at all.
        let mut success = true;
        let mut transferred = false;
        for device in self.devices.values() {
            match device.flush().await {
                Ok(did_work) => transferred |= did_work,
                Err(e) => {
                    info!("Failed to flush device {}: {}", device.get_id(), e);
                    success = false;
                }
            }
        }

        self.last_flush_time = Some(Instant::now());
        if success {
            self.flush_retry_deadline = None;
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
            let retry_at = Instant::now() + FLUSH_RETRY_DELAY;
            self.flush_retry_deadline = Some(retry_at);
            self.flush_deadline = Some(retry_at);
            crate::tlog!(
                "FLUSH failed after {} ms -> retry in {} ms",
                started.elapsed().as_millis(),
                FLUSH_RETRY_DELAY.as_millis()
            );
        }
    }

    /// Send a small-window frame to every device. Returns true if at least one
    /// device accepted it.
    async fn send_window_frame(&self, frame: &WindowFrame, context: &str) -> bool {
        let (mode, cpu, mem, time_s, gpu) = frame;
        let mut sent_any = false;
        for device in self.devices.values() {
            match device
                .set_small_window_data(*mode, *cpu, *mem, time_s, *gpu)
                .await
            {
                Ok(()) => sent_any = true,
                Err(e) => debug!("{} {}: {}", context, device.get_id(), e),
            }
        }
        sent_any
    }

    /// Build the current keep-alive frame and send it if it differs from the
    /// last successfully sent frame. `last_window` is only updated when at
    /// least one device accepted the frame, so a failed write is retried on the
    /// next tick.
    async fn send_keep_alive_frame(&mut self) -> bool {
        use chrono::Local;
        let now = Local::now();
        let time_str = now.format("%H:%M:%S").to_string();
        let frame: WindowFrame = (
            self.config.display_mode,
            self.cpu_usage,
            self.mem_usage,
            time_str,
            self.gpu_usage,
        );
        if self.last_window.as_ref() == Some(&frame) {
            return false;
        }
        let sent = self
            .send_window_frame(&frame, "Failed to send keep-alive to")
            .await;
        if sent {
            self.last_window = Some(frame);
        }
        sent
    }

    /// Re-send the pending mode-change frame scheduled by `cycle_small_window`.
    async fn send_pending_repeat(&mut self) {
        let Some((frame, _)) = self.pending_repeat.take() else {
            return;
        };
        let _ = self
            .send_window_frame(&frame, "Failed to re-send small window frame")
            .await;
    }

    async fn handle_device_event(&mut self, device_id: &str, event: ButtonEvent) {
        debug!("Button event from {}: {:?}", device_id, event);
        let key = (device_id.to_string(), event.index);
        // State dedup keyed per device and button: the same edge twice in a
        // row is a duplicate report, and a release without a preceding press
        // (e.g. from a mid-press reset) must not produce an orphan KeyUp.
        match (event.pressed, self.pressed_state.get(&key)) {
            (true, Some(true)) => {
                crate::tlog!("DEDUP {} idx={} (already pressed)", device_id, event.index);
                return;
            }
            (false, Some(false)) => {
                crate::tlog!("DEDUP {} idx={} (already released)", device_id, event.index);
                return;
            }
            (false, None) => {
                crate::tlog!("DROP {} idx={} orphan release", device_id, event.index);
                return;
            }
            _ => {}
        }
        self.pressed_state.insert(key, event.pressed);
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
            // Never block the HID loop on OpenDeck being slow: if the
            // forwarder queue is full the event is dropped with a warning.
            if let Err(e) = tx.try_send(outbound) {
                match e {
                    mpsc::error::TrySendError::Full(_) => {
                        warn!(
                            "Dropping hardware event from {}: outbound queue full",
                            device_id
                        );
                    }
                    mpsc::error::TrySendError::Closed(_) => {
                        debug!("Hardware event forwarder is closed");
                    }
                }
            }
        }
    }

    /// Remove a device whose reader task ended (read error / unplug), clear its
    /// per-device state, and tell OpenDeck it is gone.
    fn handle_reader_ended(&mut self, device_id: &str) {
        let removed = self.devices.remove(device_id).is_some();
        self.pressed_state.retain(|(id, _), _| id != device_id);
        warn!(
            "Device {} reader ended ({}); no longer forwarding input",
            device_id,
            if removed {
                "removed"
            } else {
                "not in device set"
            }
        );
        if let Some(ref tx) = self.hw_event_tx {
            let event = HardwareEvent::DeviceDisconnected {
                device_id: device_id.to_string(),
            };
            if let Err(e) = tx.try_send(event) {
                debug!("Failed to queue DeviceDisconnected: {}", e);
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
    /// renders one frame behind). The second send is scheduled on the event
    /// loop instead of sleeping here, so input, keep-alive and flushes are not
    /// blocked for 60 ms.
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
        let frame: WindowFrame = (
            mode_byte,
            self.cpu_usage,
            self.mem_usage,
            time_str,
            self.gpu_usage,
        );

        // Remember what we just sent so the keep-alive doesn't immediately
        // re-send the identical frame before the repeat below.
        self.last_window = Some(frame.clone());
        // The firmware renders the small window one frame behind the last
        // received payload: a single mode-change frame still paints the
        // *previous* display until the next frame arrives (up to 1 s later
        // via keep-alive), which reads as a flash. Schedule the frame once
        // more after a short delay so the switch is applied within ~60 ms.
        self.pending_repeat = Some((frame.clone(), Instant::now() + WINDOW_REPEAT_DELAY));

        if !self
            .send_window_frame(&frame, "Failed to update small window after mode cycle")
            .await
            && !self.devices.is_empty()
        {
            warn!("Failed to update small window after mode cycle on any device");
        }
    }
}

/// Resolve when the process should shut down (SIGINT/SIGTERM on Unix, Ctrl-C
/// on Windows). Signal-handler registration failures are logged: the future
/// stays pending instead of spuriously resolving and exiting right away.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to install SIGINT handler: {}", e);
                return std::future::pending::<()>().await;
            }
        };
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to install SIGTERM handler: {}", e);
                return std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = sigint.recv() => info!("Received SIGINT, shutting down..."),
            _ = sigterm.recv() => info!("Received SIGTERM, shutting down..."),
        }
    }
    #[cfg(windows)]
    {
        match signal::ctrl_c().await {
            Ok(()) => info!("Received Ctrl-C, shutting down..."),
            Err(e) => {
                error!("Failed to listen for Ctrl-C: {}", e);
                std::future::pending::<()>().await;
            }
        }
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
            flush_retry_deadline: None,
            debounce_delay: DEBOUNCE_DELAY,
            min_flush_interval: MIN_FLUSH_INTERVAL,
            cycle_rx,
            last_window: None,
            pending_repeat: None,
            pressed_state: HashMap::new(),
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

        let press = ButtonEvent {
            index: 3,
            pressed: true,
            state: 1,
        };
        daemon.handle_device_event("test_device", press).await;
        let release = ButtonEvent {
            index: 3,
            pressed: false,
            state: 0,
        };
        daemon.handle_device_event("test_device", release).await;

        assert!(matches!(
            hw_event_rx.try_recv(),
            Ok(HardwareEvent::KeyDown { key_index: 3, .. })
        ));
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
    async fn test_orphan_release_is_dropped() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let release = ButtonEvent {
            index: 4,
            pressed: false,
            state: 0,
        };
        daemon.handle_device_event("test_device", release).await;

        assert!(
            hw_event_rx.try_recv().is_err(),
            "release without a preceding press must not be forwarded"
        );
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

    #[tokio::test]
    async fn test_dedup_state_is_per_device() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let press = ButtonEvent {
            index: 2,
            pressed: true,
            state: 1,
        };
        daemon.handle_device_event("device_a", press).await;
        daemon.handle_device_event("device_b", press).await;

        assert!(matches!(
            hw_event_rx.try_recv(),
            Ok(HardwareEvent::KeyDown { ref device_id, key_index: 2, .. }) if device_id == "device_a"
        ));
        assert!(
            matches!(
                hw_event_rx.try_recv(),
                Ok(HardwareEvent::KeyDown { ref device_id, key_index: 2, .. }) if device_id == "device_b"
            ),
            "one device's press must not suppress another device's press"
        );
    }

    #[tokio::test]
    async fn test_reader_ended_clears_state_and_notifies() {
        let (hw_event_tx, mut hw_event_rx) = mpsc::channel(10);
        let mut daemon = test_daemon(Some(hw_event_tx));

        let press = ButtonEvent {
            index: 1,
            pressed: true,
            state: 1,
        };
        daemon.handle_device_event("dev", press).await;
        assert!(hw_event_rx.try_recv().is_ok());

        daemon.handle_reader_ended("dev");
        assert!(
            daemon
                .pressed_state
                .keys()
                .all(|(device_id, _)| device_id != "dev"),
            "per-device dedup state must be cleared on reader exit"
        );
        assert!(matches!(
            hw_event_rx.try_recv(),
            Ok(HardwareEvent::DeviceDisconnected { ref device_id }) if device_id == "dev"
        ));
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

    #[test]
    fn test_schedule_flush_does_not_shorten_retry_deadline() {
        let mut daemon = test_daemon(None);
        let retry = Instant::now() + Duration::from_millis(500);
        daemon.flush_retry_deadline = Some(retry);
        // A command arrives shortly after the failed flush.
        daemon.last_flush_time = Some(Instant::now());

        daemon.schedule_flush();
        let deadline = daemon.flush_deadline.expect("deadline scheduled");
        assert!(
            deadline >= retry,
            "plugin commands must not move a pending retry earlier"
        );

        // Once the retry succeeded, normal debouncing applies again.
        daemon.flush_retry_deadline = None;
        daemon.last_flush_time = Some(Instant::now());
        daemon.schedule_flush();
        let deadline = daemon.flush_deadline.expect("deadline scheduled");
        assert!(
            deadline < retry,
            "no retry pending: normal debounce applies"
        );
    }

    #[tokio::test]
    async fn test_keep_alive_failure_keeps_last_window_unset() {
        let mut daemon = test_daemon(None);
        assert!(!daemon.send_keep_alive_frame().await);
        assert!(
            daemon.last_window.is_none(),
            "a frame that no device accepted must not be recorded as sent"
        );
    }

    #[tokio::test]
    async fn test_cycle_small_window_records_frame_and_schedules_repeat() {
        let mut daemon = test_daemon(None);
        daemon.cycle_small_window().await;

        assert_eq!(daemon.config.display_mode, WINDOW_MODE_CLOCK);
        assert_eq!(
            daemon.last_window.as_ref().map(|frame| frame.0),
            Some(WINDOW_MODE_CLOCK)
        );
        let (frame, repeat_at) = daemon
            .pending_repeat
            .clone()
            .expect("second mode-change frame must be scheduled");
        assert_eq!(frame.0, WINDOW_MODE_CLOCK);
        assert!(repeat_at > Instant::now());
    }
}
