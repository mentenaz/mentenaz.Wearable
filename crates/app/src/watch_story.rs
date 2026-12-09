//! A real UI for the BLE bridge in `watch_ble.rs`, replacing the hardcoded smoke test that
//! used to live in `lib.rs`'s `nativeStart`. Everything here is read/written only on the GPUI
//! render thread; `watch_ble::drain_events()` is how events cross over from the JNI callback
//! thread, polled on a timer (same pattern `ProgressStory` uses for its animation).

use std::time::Duration;

use gpui::{App, Context, Entity, FocusHandle, Focusable, Render, Task, Window, div, prelude::*};
use gpui_component::{ActiveTheme as _, Disableable as _, button::Button, h_flex, v_flex};

use crate::watch_ble::{self, WatchEvent};

/// Hardcoded to the watch used throughout this project's BLE research - see
/// `E:\mentenaz\watch-research\NOTES.md`. A real device picker is future work.
const RESEARCH_WATCH_MAC: &str = "FE:8C:00:D4:3F:A3";

pub struct WatchStory {
    focus_handle: FocusHandle,
    connected: bool,
    step_goal: Option<u32>,
    /// Today's heart-rate samples, flattened across however many frames have arrived so far
    /// (each frame's first byte is a sequence number, stripped here - samples are appended in
    /// the order their frames arrive, which is the order the watch sends them in).
    heart_rate_samples: Vec<u8>,
    last_unknown: Option<(i8, Vec<u8>)>,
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
            connected: false,
            step_goal: None,
            heart_rate_samples: Vec::new(),
            last_unknown: None,
            _poll_task: poll_task,
        }
    }

    fn apply(&mut self, event: WatchEvent) {
        match event {
            WatchEvent::Ready => self.connected = true,
            WatchEvent::Disconnected => {
                self.connected = false;
                self.step_goal = None;
                self.heart_rate_samples.clear();
            }
            WatchEvent::HeartRateFrame(payload) => {
                // First byte is the frame's sequence number, not a sample.
                self.heart_rate_samples.extend_from_slice(&payload[1..]);
            }
            WatchEvent::StepGoal(goal) => self.step_goal = Some(goal),
            WatchEvent::Unknown { cmd, payload } => self.last_unknown = Some((cmd, payload)),
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        watch_ble::connect(RESEARCH_WATCH_MAC);
        cx.notify();
    }

    fn query_heart_rate(&mut self, cx: &mut Context<Self>) {
        self.heart_rate_samples.clear();
        let frame = watch_protocol::build_frame(watch_protocol::cmd::TODAY_HEART_RATE, &[0]);
        watch_ble::send_frame(&frame);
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
                if self.connected { "connected" } else { "disconnected" }
            ))
            .child(
                h_flex().gap_2().child(
                    Button::new("connect")
                        .label("Connect")
                        .disabled(self.connected)
                        .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("query-heart-rate")
                            .label("Query heart rate")
                            .disabled(!self.connected)
                            .on_click(cx.listener(|this, _, _, cx| this.query_heart_rate(cx))),
                    )
                    .child(
                        Button::new("query-step-goal")
                            .label("Query step goal")
                            .disabled(!self.connected)
                            .on_click(cx.listener(|this, _, _, cx| this.query_step_goal(cx))),
                    ),
            )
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
            .children(self.last_unknown.as_ref().map(|(cmd, payload)| {
                div().text_color(cx.theme().muted_foreground).child(format!(
                    "Last unrecognized frame: cmd={cmd} payload={payload:02X?}"
                ))
            }))
    }
}
