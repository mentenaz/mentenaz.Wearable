//! The MoYoung/Da Fit BLE command protocol (protocol variant V2, confirmed against a real
//! ZL54CJ and ZL02CPRO), reverse-engineered from the decompiled Da Fit app and confirmed live
//! against both watches. See `E:\mentenaz\watch-research\NOTES.md` for the full research trail;
//! this crate carries only what's been confirmed to actually work.
//!
//! Frame layout (from `C4697Pw3.a(cmd, payload)` in the decompiled app):
//! `[0]=0xFE [1]=0xEA [2]=flag [3]=length(low byte) [4]=cmd [5..]=payload`.
//! `flag` is `0x10` only when the negotiated BLE packet size is exactly 20 bytes (we never hit
//! this in practice); otherwise it's `0x20 + (length >> 8)`, i.e. the length's 9th bit folded
//! into the flag's low bit. `length` counts the whole frame, header included.

#![forbid(unsafe_code)]

/// Confirmed command codes. Byte values match the decompiled Da Fit constants exactly (as
/// signed bytes - e.g. `cmd::HISTORY_STEPS` is `-74`, which is `0xB6` on the wire).
pub mod cmd {
    /// Query today's heart-rate samples. Payload `[0]`. Response is one or more frames with a
    /// sequence byte (0-based) as the first payload byte, followed by ~72 bpm samples per
    /// frame (`0x00` = no reading for that slot). Confirmed: returns a single all-zero frame
    /// when the watch has no heart-rate data for the day, instead of a multi-frame reply.
    pub const TODAY_HEART_RATE: i8 = 53;

    /// Query the daily step goal. No payload. Response payload is a 4-byte little-endian
    /// step-count goal (confirmed: `10000` on both the ZL54CJ and ZL02CPRO).
    pub const STEP_GOAL: i8 = 38;

    /// "Select history day" - must be sent immediately before `HISTORY_STEPS` when day <= 2
    /// (see `C12100tO3.java`). Payload `[CRPHistoryDay value]` (0 = today, 1 = yesterday, ...).
    /// Confirmed sent correctly but drew no response on either watch; leading hypothesis is
    /// the watch stays silent when it has no step data to report for that day (both watches
    /// used for testing weren't actually worn). Not yet confirmed with real step data present.
    pub const SELECT_HISTORY_DAY: i8 = 51;

    /// Query historical step data for a day. Payload `[0, CRPHistoryDay value]`. Must be
    /// preceded by `SELECT_HISTORY_DAY` with the same day value when day <= 2. See
    /// `SELECT_HISTORY_DAY`'s doc for the current no-response caveat.
    pub const HISTORY_STEPS: i8 = -74;

    /// Query device info. Payload `[0]`. Not yet decoded on the response side (we've instead
    /// read device info via the standard `0x180A` GATT characteristics, which is simpler).
    pub const DEVICE_INFO: i8 = -70;

    /// Set the watch's clock. Payload is a 4-byte **big-endian** Unix timestamp (seconds)
    /// followed by a trailing `0x08` (purpose unconfirmed - present in every real call).
    /// Confirmed: write acknowledged by the watch (no response frame expected - it's a
    /// fire-and-forget "set", not a query).
    pub const SET_TIME: i8 = 49;

    /// Set the watch's timezone. Payload is `[0x07, 0x00]` followed by a 4-byte
    /// **little-endian** signed offset in seconds from UTC. Always sent right after
    /// `SET_TIME` as part of `syncTime()`. Same fire-and-forget caveat as `SET_TIME`.
    pub const SET_TIMEZONE: i8 = -69;
}

/// Builds a command frame exactly like `C4697Pw3.a(cmd, payload)` in the decompiled Da Fit
/// code. `payload` may be empty.
pub fn build_frame(cmd: i8, payload: &[u8]) -> Vec<u8> {
    let total = payload.len() + 5;
    let mut frame = Vec::with_capacity(total);
    frame.push(0xFE);
    frame.push(0xEA);
    // The MTU==20 special case (flag 0x10) is never hit in practice (we don't request a
    // 20-byte MTU), so this always takes the `else` branch from the decompiled code.
    frame.push(0x20 | ((total >> 8) as u8 & 1));
    frame.push((total & 0xFF) as u8);
    frame.push(cmd as u8);
    frame.extend_from_slice(payload);
    frame
}

/// A parsed, complete command frame (cmd + payload only - the `FE EA | flag | length` header
/// has already been validated and stripped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub cmd: i8,
    pub payload: &'a [u8],
}

/// Reassembles raw BLE notification payloads (from the `fee3` characteristic) into complete
/// command frames, mirroring `c2()` in the decompiled dispatcher
/// (`com/android/mltcode/paycertificationapi/C8788ik3.java`). In practice, every response we've
/// captured so far has arrived as a single BLE notification already containing a complete
/// frame (up to 78 bytes), suggesting the negotiated ATT MTU is large enough that the watch
/// never needs to split a frame across multiple notifications for the commands tested so far -
/// but larger transfers (firmware, photos, watch faces) are known from the decompiled code to
/// use additional chunking layers, so this reassembler exists to not depend on that being true
/// for everything.
#[derive(Debug, Default)]
pub struct FrameReassembler {
    buffer: Vec<u8>,
    declared_len: Option<usize>,
}

impl FrameReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one raw BLE notification payload. Returns a complete frame's bytes (header
    /// included - pass to [`parse`] next) once enough chunks have arrived, or `None` if more
    /// are still needed. Malformed input (bad header, declared length too short, or more bytes
    /// than declared) resets the reassembler and returns `None`.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        if self.declared_len.is_none() {
            if chunk.len() < 4 || chunk[0] != 0xFE || chunk[1] != 0xEA {
                self.reset();
                return None;
            }
            let flag = chunk[2];
            let len_byte = chunk[3];
            let total = if flag == 0x10 {
                len_byte as usize
            } else {
                (((flag & 1) as usize) << 8) | len_byte as usize
            };
            if total < 5 {
                self.reset();
                return None;
            }
            self.declared_len = Some(total);
        }

        let declared = self.declared_len.unwrap();
        let remaining = declared.saturating_sub(self.buffer.len());
        if chunk.len() > remaining {
            self.reset();
            return None;
        }
        self.buffer.extend_from_slice(chunk);
        if self.buffer.len() >= declared {
            let frame = std::mem::take(&mut self.buffer);
            self.declared_len = None;
            Some(frame)
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.buffer.clear();
        self.declared_len = None;
    }
}

/// Parses a complete frame's bytes (as produced by [`FrameReassembler::feed`], or a single raw
/// notification already known to be complete) into its cmd and payload. Returns `None` if the
/// header doesn't match or the frame is too short to contain a cmd byte.
pub fn parse(frame: &[u8]) -> Option<Frame<'_>> {
    if frame.len() < 5 || frame[0] != 0xFE || frame[1] != 0xEA {
        return None;
    }
    Some(Frame {
        cmd: frame[4] as i8,
        payload: &frame[5..],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn builds_today_heart_rate_request_exactly_as_captured() {
        // Captured from the probe app: SEND cmd=53 frame=FE EA 20 06 35 00
        assert_eq!(
            build_frame(cmd::TODAY_HEART_RATE, &[0]),
            hex("FE EA 20 06 35 00")
        );
    }

    #[test]
    fn builds_step_goal_request_with_empty_payload() {
        // Captured: SEND cmd=38 frame=FE EA 20 05 26
        assert_eq!(build_frame(cmd::STEP_GOAL, &[]), hex("FE EA 20 05 26"));
    }

    #[test]
    fn builds_set_time_request_exactly_as_captured() {
        // Captured: SEND cmd=49 (set time) frame=FE EA 20 0A 31 6B 18 E0 B0 08
        assert_eq!(
            build_frame(cmd::SET_TIME, &hex("6B 18 E0 B0 08")),
            hex("FE EA 20 0A 31 6B 18 E0 B0 08")
        );
    }

    #[test]
    fn parses_step_goal_response() {
        // Captured response: FE EA 20 09 26 10 27 00 00 -> goal = 10000 (little-endian u32)
        let frame = hex("FE EA 20 09 26 10 27 00 00");
        let parsed = parse(&frame).unwrap();
        assert_eq!(parsed.cmd, 0x26);
        let goal = u32::from_le_bytes(parsed.payload.try_into().unwrap());
        assert_eq!(goal, 10_000);
    }

    #[test]
    fn parses_unhandled_push_as_negative_cmd_byte() {
        // Captured spontaneous push: FE EA 20 07 F9 02 00, cmd 0xF9 = -7 signed.
        let frame = hex("FE EA 20 07 F9 02 00");
        let parsed = parse(&frame).unwrap();
        assert_eq!(parsed.cmd, -7);
        assert_eq!(parsed.payload, &[0x02, 0x00]);
    }

    #[test]
    fn reassembler_passes_through_a_single_complete_notification() {
        // Every multi-byte response captured so far has arrived in one BLE notification already
        // containing the whole frame - this is the common case in practice.
        let frame = hex("FE EA 20 09 26 10 27 00 00");
        let mut r = FrameReassembler::new();
        assert_eq!(r.feed(&frame), Some(frame));
    }

    #[test]
    fn reassembler_joins_two_split_chunks() {
        let full = hex("FE EA 20 09 26 10 27 00 00");
        let mut r = FrameReassembler::new();
        assert_eq!(r.feed(&full[..4]), None);
        assert_eq!(r.feed(&full[4..]), Some(full));
    }

    #[test]
    fn reassembler_recovers_after_a_malformed_chunk() {
        let mut r = FrameReassembler::new();
        assert_eq!(r.feed(&[0, 1, 2, 3]), None); // bad header, silently dropped
        let full = hex("FE EA 20 05 26");
        assert_eq!(r.feed(&full), Some(full));
    }
}
