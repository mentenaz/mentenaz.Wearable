//! JNI bridge between Rust and `WatchBle.java`, giving the app a way to talk to the smartwatch
//! directly over BLE (MoYoung/Da Fit protocol variant V2), independent of the Da Fit app. Frame
//! building/parsing lives in the `watch_protocol` crate; this module only moves bytes across
//! the JNI boundary and wires notifications back into logging for now. Mirrors the pattern in
//! `ime.rs` (JNI call-out) and `lib.rs`'s `nativeSurfaceCreated` etc. (JNI call-in).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use jni_sys::{JNI_OK, JNIEnv, JavaVM, jbyteArray, jclass, jstring, jvalue};
use watch_protocol::{FrameReassembler, cmd};

/// A watch event, already interpreted from the raw frame where we know how - see
/// `watch_protocol::cmd` for which commands are decoded. Consumed by polling
/// [`drain_events`] (there's no async notification mechanism here; see `watch_story.rs` for how
/// it's turned into GPUI entity updates).
#[derive(Debug, Clone)]
pub enum WatchEvent {
    /// `fee2`/`fee3` are subscribed and ready to accept commands.
    Ready,
    /// The connection ended, or never got far enough to be usable.
    Disconnected,
    /// One frame of today's heart-rate samples (cmd 53). The first byte is the sequence number
    /// (0-based), the rest are bpm samples (`0` = no reading for that slot).
    HeartRateFrame(Vec<u8>),
    /// The daily step goal (cmd 38), already decoded from its little-endian u32 payload.
    StepGoal(u32),
    /// Anything else - logged by the UI, if at all, rather than acted on.
    Unknown { cmd: i8, payload: Vec<u8> },
    /// A BLE advertisement seen during a scan started by [`start_scan`]. Every nearby device is
    /// reported, not just watches - there's no reliable scan-time filter for this watch's
    /// service (see `WatchBle.startScan`'s doc), so the picker has to go by name.
    DeviceFound { name: String, mac: String },
    /// The battery level (0-100), read via the standard GATT battery service - not part of the
    /// FEEA command protocol, so it arrives separately from the other events here.
    BatteryLevel(u8),
}

static EVENTS: Mutex<VecDeque<WatchEvent>> = Mutex::new(VecDeque::new());

fn push_event(event: WatchEvent) {
    EVENTS.lock().unwrap().push_back(event);
}

/// Drains every event queued since the last call. Meant to be polled periodically (see
/// `watch_story.rs`), since GPUI entities can only be updated from the thread that owns them,
/// which the JNI callbacks here don't run on.
pub fn drain_events() -> Vec<WatchEvent> {
    EVENTS.lock().unwrap().drain(..).collect()
}

/// Handles needed to call `WatchBle`'s static Java methods from any thread. Raw pointers are
/// not `Send`, so these are carried as addresses (same pattern as `ime.rs`'s `registration`).
struct Registration {
    vm: usize,
    class: usize, // global ref to the WatchBle class
    connect: usize,
    send_frame: usize,
    disconnect: usize,
    start_scan: usize,
    stop_scan: usize,
    try_reconnect_last_device: usize,
    get_timezone_offset_seconds: usize,
}

// SAFETY: the addresses are to a JavaVM, a global class ref and method IDs, all of which stay
// valid and are safe to use from any thread for the life of the process.
unsafe impl Send for Registration {}
unsafe impl Sync for Registration {}

static REGISTRATION: OnceLock<Registration> = OnceLock::new();
static REASSEMBLER: Mutex<Option<FrameReassembler>> = Mutex::new(None);

/// Looks up `WatchBle` and its methods, so [`connect`]/[`send_command`]/[`disconnect`] can call
/// into Java later from any thread. Call once, early (e.g. from `nativeStart`).
///
/// # Safety
///
/// `env` must be a valid JNI environment for the current thread.
pub unsafe fn register(env: *mut JNIEnv) {
    let registration = unsafe {
        let jni = &**env;
        let (
            Some(get_vm),
            Some(find_class),
            Some(new_global_ref),
            Some(get_method),
        ) = (
            jni.GetJavaVM,
            jni.FindClass,
            jni.NewGlobalRef,
            jni.GetStaticMethodID,
        )
        else {
            log::error!("JNI functions needed for WatchBle are unavailable");
            return;
        };

        let class = find_class(env, c"dev/gpui/mobile/WatchBle".as_ptr());
        if class.is_null() {
            log::error!("Could not find dev.gpui.mobile.WatchBle");
            return;
        }

        let connect = get_method(
            env,
            class,
            c"connect".as_ptr(),
            c"(Ljava/lang/String;)V".as_ptr(),
        );
        let send_frame = get_method(env, class, c"sendFrame".as_ptr(), c"([B)V".as_ptr());
        let disconnect = get_method(env, class, c"disconnect".as_ptr(), c"()V".as_ptr());
        let start_scan = get_method(env, class, c"startScan".as_ptr(), c"()V".as_ptr());
        let stop_scan = get_method(env, class, c"stopScan".as_ptr(), c"()V".as_ptr());
        let try_reconnect_last_device = get_method(
            env,
            class,
            c"tryReconnectLastDevice".as_ptr(),
            c"()V".as_ptr(),
        );
        let get_timezone_offset_seconds = get_method(
            env,
            class,
            c"getTimezoneOffsetSeconds".as_ptr(),
            c"()I".as_ptr(),
        );
        if connect.is_null()
            || send_frame.is_null()
            || disconnect.is_null()
            || start_scan.is_null()
            || stop_scan.is_null()
            || try_reconnect_last_device.is_null()
            || get_timezone_offset_seconds.is_null()
        {
            log::error!("Could not find one or more WatchBle methods");
            return;
        }

        let mut vm: *mut JavaVM = std::ptr::null_mut();
        if get_vm(env, &mut vm) != JNI_OK {
            log::error!("Could not get the Java VM");
            return;
        }
        let class = new_global_ref(env, class);

        Registration {
            vm: vm as usize,
            class: class as usize,
            connect: connect as usize,
            send_frame: send_frame as usize,
            disconnect: disconnect as usize,
            start_scan: start_scan as usize,
            stop_scan: stop_scan as usize,
            try_reconnect_last_device: try_reconnect_last_device as usize,
            get_timezone_offset_seconds: get_timezone_offset_seconds as usize,
        }
    };
    let _ = REGISTRATION.set(registration);
}

/// Attaches the current thread to the JVM and runs `f` with a live `JNIEnv`. Returns `None` if
/// [`register`] hasn't run yet or attaching fails.
fn with_env<T>(f: impl FnOnce(*mut JNIEnv) -> T) -> Option<T> {
    let registration = REGISTRATION.get()?;
    // SAFETY: the VM pointer came from a real `GetJavaVM` call in `register` and is never
    // invalidated for the life of the process.
    unsafe {
        let vm = registration.vm as *mut JavaVM;
        let mut env: *mut c_void = std::ptr::null_mut();
        let attach = (**vm).AttachCurrentThread?;
        if attach(vm, &mut env, std::ptr::null_mut()) != JNI_OK {
            log::error!("Could not attach thread to the Java VM");
            return None;
        }
        Some(f(env.cast::<JNIEnv>()))
    }
}

/// Starts a connection to the watch at this MAC address (e.g. `"FE:8C:00:D4:3F:A3"`).
pub fn connect(mac: &str) {
    with_env(|env| unsafe {
        let Some(registration) = REGISTRATION.get() else {
            return;
        };
        let jni = &**env;
        let (Some(new_string), Some(call)) = (jni.NewStringUTF, jni.CallStaticVoidMethodA) else {
            log::error!("JNI string/call functions are unavailable");
            return;
        };
        let Ok(c_mac) = std::ffi::CString::new(mac) else {
            return;
        };
        let jmac: jstring = new_string(env, c_mac.as_ptr());
        let args = [jvalue { l: jmac as _ }];
        call(
            env,
            registration.class as jclass,
            registration.connect as _,
            args.as_ptr(),
        );
    });
}

/// Sends a pre-built command frame (see `watch_protocol::build_frame`) to the watch.
pub fn send_frame(frame: &[u8]) {
    with_env(|env| unsafe {
        let Some(registration) = REGISTRATION.get() else {
            return;
        };
        let jni = &**env;
        let (Some(new_array), Some(set_region), Some(call)) = (
            jni.NewByteArray,
            jni.SetByteArrayRegion,
            jni.CallStaticVoidMethodA,
        ) else {
            log::error!("JNI byte array functions are unavailable");
            return;
        };
        let array: jbyteArray = new_array(env, frame.len() as i32);
        if array.is_null() {
            return;
        }
        set_region(env, array, 0, frame.len() as i32, frame.as_ptr().cast());
        let args = [jvalue { l: array as _ }];
        call(
            env,
            registration.class as jclass,
            registration.send_frame as _,
            args.as_ptr(),
        );
    });
}

/// Ends the connection to the watch, if any.
pub fn disconnect() {
    call_no_args(|r| r.disconnect);
}

/// Starts scanning for nearby BLE devices. Every advertisement seen is reported as a
/// [`WatchEvent::DeviceFound`] through [`drain_events`].
pub fn start_scan() {
    call_no_args(|r| r.start_scan);
}

/// Stops an in-progress scan. Harmless if none is running.
pub fn stop_scan() {
    call_no_args(|r| r.stop_scan);
}

/// Reconnects to whichever watch was last successfully connected to, if any. Meant to be
/// called once at startup (see `lib.rs`'s `nativeStart`).
pub fn try_reconnect_last_device() {
    call_no_args(|r| r.try_reconnect_last_device);
}

/// The device's current UTC offset in seconds (e.g. `7200` for UTC+2), for the `SET_TIMEZONE`
/// command. Rust has no portable way to read this on Android, so it's queried from Java instead.
pub fn timezone_offset_seconds() -> Option<i32> {
    with_env(|env| unsafe {
        let registration = REGISTRATION.get()?;
        let jni = &**env;
        let call = jni.CallStaticIntMethodA?;
        Some(call(
            env,
            registration.class as jclass,
            registration.get_timezone_offset_seconds as _,
            std::ptr::null(),
        ))
    })
    .flatten()
}

fn call_no_args(method: impl FnOnce(&Registration) -> usize) {
    with_env(|env| unsafe {
        let Some(registration) = REGISTRATION.get() else {
            return;
        };
        let jni = &**env;
        let Some(call) = jni.CallStaticVoidMethodA else {
            return;
        };
        call(
            env,
            registration.class as jclass,
            method(registration) as _,
            std::ptr::null(),
        );
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_gpui_mobile_WatchBle_nativeBleReady(
    _env: *mut JNIEnv,
    _class: jclass,
) {
    log::info!("watch_ble: ready (fee2 writable)");
    *REASSEMBLER.lock().unwrap() = Some(FrameReassembler::new());
    push_event(WatchEvent::Ready);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_gpui_mobile_WatchBle_nativeBleDisconnected(
    _env: *mut JNIEnv,
    _class: jclass,
) {
    log::info!("watch_ble: disconnected");
    *REASSEMBLER.lock().unwrap() = None;
    push_event(WatchEvent::Disconnected);
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_gpui_mobile_WatchBle_nativeBleNotify(
    env: *mut JNIEnv,
    _class: jclass,
    data: jbyteArray,
) {
    // SAFETY: JNI passes a valid environment and a non-null byte array.
    let bytes = unsafe {
        let jni = &**env;
        let (Some(array_length), Some(get_region)) =
            (jni.GetArrayLength, jni.GetByteArrayRegion)
        else {
            log::error!("JNI array functions are unavailable");
            return;
        };
        let length = array_length(env, data);
        let mut buffer = vec![0i8; length as usize];
        get_region(env, data, 0, length, buffer.as_mut_ptr());
        buffer.into_iter().map(|b| b as u8).collect::<Vec<u8>>()
    };

    let mut guard = REASSEMBLER.lock().unwrap();
    let Some(reassembler) = guard.as_mut() else {
        log::warn!("watch_ble: notify before ready, dropping {} bytes", bytes.len());
        return;
    };
    if let Some(frame) = reassembler.feed(&bytes) {
        match watch_protocol::parse(&frame) {
            Some(parsed) => {
                log::info!("watch_ble: cmd={} payload={:02X?}", parsed.cmd, parsed.payload);
                let event = match parsed.cmd {
                    cmd::TODAY_HEART_RATE => WatchEvent::HeartRateFrame(parsed.payload.to_vec()),
                    cmd::STEP_GOAL => match parsed.payload.try_into() {
                        Ok(bytes) => WatchEvent::StepGoal(u32::from_le_bytes(bytes)),
                        Err(_) => WatchEvent::Unknown {
                            cmd: parsed.cmd,
                            payload: parsed.payload.to_vec(),
                        },
                    },
                    _ => WatchEvent::Unknown {
                        cmd: parsed.cmd,
                        payload: parsed.payload.to_vec(),
                    },
                };
                push_event(event);
            }
            None => log::warn!("watch_ble: malformed frame {:02X?}", frame),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_dev_gpui_mobile_WatchBle_nativeBleDeviceFound(
    env: *mut JNIEnv,
    _class: jclass,
    name: jstring,
    mac: jstring,
) {
    // SAFETY: JNI passes a valid environment and non-null strings (possibly empty, never null,
    // per WatchBle.java's scan callback).
    let (name, mac) = unsafe {
        let jni = &**env;
        let (Some(get_len), Some(get_region)) = (jni.GetStringLength, jni.GetStringRegion) else {
            log::error!("JNI string functions are unavailable");
            return;
        };
        let read = |s: jstring| {
            let length = get_len(env, s);
            let mut units = vec![0u16; length as usize];
            get_region(env, s, 0, length, units.as_mut_ptr());
            String::from_utf16_lossy(&units)
        };
        (read(name), read(mac))
    };
    push_event(WatchEvent::DeviceFound { name, mac });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_gpui_mobile_WatchBle_nativeBleBatteryLevel(
    _env: *mut JNIEnv,
    _class: jclass,
    percent: jni_sys::jint,
) {
    push_event(WatchEvent::BatteryLevel(percent as u8));
}
