//! A real UI for the BLE bridge in `watch_ble.rs`, replacing the hardcoded smoke test that
//! used to live in `lib.rs`'s `nativeStart`. Everything here is read/written only on the GPUI
//! render thread; `watch_ble::drain_events()` is how events cross over from the JNI callback
//! thread, polled on a timer (same pattern `ProgressStory` uses for its animation).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, Render, SharedString, Task, Window, div, px,
    prelude::*,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, button::Button, h_flex, scroll::ScrollableElement as _,
    v_flex,
};

use crate::watch_ble::{self, WatchEvent};

pub struct WatchStory {
    focus_handle: FocusHandle,
    scanning: bool,
    /// Discovered devices, in first-seen order, deduplicated by MAC (an advertisement repeats
    /// many times a second while scanning).
    devices: Vec<(String, String)>,
    connected: bool,
    battery: Option<u8>,
    step_goal: Option<u32>,
    /// Today's heart-rate samples, flattened across however many frames have arrived so far
    /// (each frame's first byte is a sequence number, stripped here - samples are appended in
    /// the order their frames arrive, which is the order the watch sends them in).
    heart_rate_samples: Vec<u8>,
    last_unknown: Option<(i8, Vec<u8>)>,
    last_time_synced: Option<u64>,
    _poll_task: Task<()>,
}

impl WatchStory {
    pub fn view(window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self::new(window, cx))
    }

    fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let poll_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let events = watch_ble::drain_events();
                if events.is_empty() {
                    continue;
                }
                let Ok(()) = this.update(cx, |this: &mut Self, cx| {
                    for event in events {
                        this.apply(event);
                    }
                    cx.notify();
                }) else {
                    break; // the view was dropped
                };
            }
        });

        Self {
            focus_handle: cx.focus_handle(),
            scanning: false,
            devices: Vec::new(),
            connected: false,
            battery: None,
            step_goal: None,
            heart_rate_samples: Vec::new(),
            last_unknown: None,
            last_time_synced: None,
            _poll_task: poll_task,
        }
    }

    fn apply(&mut self, event: WatchEvent) {
        match event {
            WatchEvent::Ready => {
                self.scanning = false;
                self.connected = true;
            }
            WatchEvent::Disconnected => {
                self.connected = false;
                self.battery = None;
                self.step_goal = None;
                self.heart_rate_samples.clear();
            }
            WatchEvent::HeartRateFrame(payload) => {
                // First byte is the frame's sequence number, not a sample.
                self.heart_rate_samples.extend_from_slice(&payload[1..]);
            }
            WatchEvent::StepGoal(goal) => self.step_goal = Some(goal),
            WatchEvent::BatteryLevel(percent) => self.battery = Some(percent),
            WatchEvent::Unknown { cmd, payload } => self.last_unknown = Some((cmd, payload)),
            WatchEvent::DeviceFound { name, mac } => {
                match self.devices.iter_mut().find(|(_, m)| *m == mac) {
                    Some(existing) => existing.0 = name,
                    None => self.devices.push((name, mac)),
                }
            }
        }
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.devices.clear();
        self.scanning = true;
        watch_ble::start_scan();
        cx.notify();
    }

    fn stop_scan(&mut self, cx: &mut Context<Self>) {
        self.scanning = false;
        watch_ble::stop_scan();
        cx.notify();
    }

    fn connect(&mut self, mac: &str, cx: &mut Context<Self>) {
        self.scanning = false;
        watch_ble::connect(mac);
        cx.notify();
    }

    fn query_heart_rate(&mut self, cx: &mut Context<Self>) {
        self.heart_rate_samples.clear();
        let frame = watch_protocol::build_frame(watch_protocol::cmd::TODAY_HEART_RATE, &[0]);
        watch_ble::send_frame(&frame);
        cx.notify();
    }

    /// Sends `SET_TIME` then `SET_TIMEZONE`, per `syncTime()` in the decompiled Da Fit code
    /// (see the research notes). Both are fire-and-forget "set" commands - the watch doesn't
    /// send a response frame for either, confirmed in the standalone probe app this was ported
    /// from, so there's nothing here to wait for or display beyond having sent them.
    fn sync_time(&mut self, cx: &mut Context<Self>) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut time_payload = [0u8; 5];
        time_payload[..4].copy_from_slice(&(seconds as u32).to_be_bytes());
        time_payload[4] = 0x08;
        watch_ble::send_frame(&watch_protocol::build_frame(
            watch_protocol::cmd::SET_TIME,
            &time_payload,
        ));

        let offset = watch_ble::timezone_offset_seconds().unwrap_or(0);
        let mut tz_payload = [0u8; 6];
        tz_payload[0] = 0x07;
        tz_payload[1] = 0x00;
        tz_payload[2..].copy_from_slice(&offset.to_le_bytes());
        watch_ble::send_frame(&watch_protocol::build_frame(
            watch_protocol::cmd::SET_TIMEZONE,
            &tz_payload,
        ));

        self.last_time_synced = Some(seconds);
        cx.notify();
    }

    fn query_step_goal(&mut self, cx: &mut Context<Self>) {
        let frame = watch_protocol::build_frame(watch_protocol::cmd::STEP_GOAL, &[]);
        watch_ble::send_frame(&frame);
        cx.notify();
    }
}

impl gpui_component_story::Story for WatchStory {
    fn title() -> &'static str {
        "Watch"
    }

    fn description() -> &'static str {
        "Direct BLE connection to the Da Fit / MoYoung smartwatch, independent of the Da Fit app."
    }

    fn new_view(window: &mut Window, cx: &mut App) -> Entity<impl Render> {
        Self::view(window, cx)
    }
}

impl Focusable for WatchStory {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WatchStory {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let non_zero_samples = self
            .heart_rate_samples
            .iter()
            .filter(|&&bpm| bpm != 0)
            .count();
        let latest_non_zero = self
            .heart_rate_samples
            .iter()
            .rev()
            .find(|&&bpm| bpm != 0)
            .copied();

        v_flex()
            .size_full()
            .p_4()
            .gap_3()
            .text_color(cx.theme().foreground)
            .child(format!(
                "Status: {}",
                if self.connected {
                    "connected"
                } else if self.scanning {
                    "scanning"
                } else {
                    "disconnected"
                }
            ))
            .when(!self.connected, |this| {
                this.child(
                    h_flex().gap_2().child(if self.scanning {
                        Button::new("stop-scan")
                            .label("Stop scan")
                            .on_click(cx.listener(|this, _, _, cx| this.stop_scan(cx)))
                    } else {
                        Button::new("scan")
                            .label("Scan for devices")
                            .on_click(cx.listener(|this, _, _, cx| this.start_scan(cx)))
                    }),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .max_h(px(256.))
                        .overflow_y_scrollbar()
                        .children(self.devices.iter().map(|(name, mac)| {
                            let label = if name.is_empty() {
                                mac.clone()
                            } else {
                                format!("{name} ({mac})")
                            };
                            let mac = mac.clone();
                            div()
                                .id(SharedString::from(mac.clone()))
                                .px_2()
                                .py_1()
                                .border_1()
                                .rounded_md()
                                .border_color(cx.theme().border)
                                .active(|style| style.bg(cx.theme().muted))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.connect(&mac, cx);
                                }))
                                .child(label)
                        })),
                )
            })
            .when(self.connected, |this| {
                this.child(match self.battery {
                    Some(percent) => format!("Battery: {percent}%"),
                    None => "Battery: -".into(),
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("query-heart-rate")
                                .label("Query heart rate")
                                .on_click(cx.listener(|this, _, _, cx| this.query_heart_rate(cx))),
                        )
                        .child(
                            Button::new("query-step-goal")
                                .label("Query step goal")
                                .on_click(cx.listener(|this, _, _, cx| this.query_step_goal(cx))),
                        )
                        .child(
                            Button::new("sync-time")
                                .label("Sync time")
                                .on_click(cx.listener(|this, _, _, cx| this.sync_time(cx))),
                        ),
                )
                .children(self.last_time_synced.map(|seconds| {
                    format!("Time last synced: {seconds} (unix seconds)")
                }))
                .child(match self.step_goal {
                    Some(goal) => format!("Step goal: {goal}"),
                    None => "Step goal: -".into(),
                })
                .child(if self.heart_rate_samples.is_empty() {
                    "Heart rate: no data yet".to_string()
                } else {
                    format!(
                        "Heart rate: {non_zero_samples}/{} readings today, latest {}",
                        self.heart_rate_samples.len(),
                        latest_non_zero
                            .map(|bpm| format!("{bpm} bpm"))
                            .unwrap_or_else(|| "n/a".into())
                    )
                })
            })
            .children(self.last_unknown.as_ref().map(|(cmd, payload)| {
                div().text_color(cx.theme().muted_foreground).child(format!(
                    "Last unrecognized frame: cmd={cmd} payload={payload:02X?}"
                ))
            }))
    }
}
