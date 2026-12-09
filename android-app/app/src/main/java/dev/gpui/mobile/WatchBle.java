package dev.gpui.mobile;

import android.Manifest;
import android.app.Activity;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothDevice;
import android.bluetooth.BluetoothGatt;
import android.bluetooth.BluetoothGattCallback;
import android.bluetooth.BluetoothGattCharacteristic;
import android.bluetooth.BluetoothGattDescriptor;
import android.bluetooth.BluetoothGattService;
import android.bluetooth.BluetoothManager;
import android.bluetooth.BluetoothProfile;
import android.bluetooth.le.BluetoothLeScanner;
import android.bluetooth.le.ScanCallback;
import android.bluetooth.le.ScanResult;
import android.bluetooth.le.ScanSettings;
import android.content.Context;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.util.Log;
import java.lang.ref.WeakReference;
import java.util.ArrayDeque;
import java.util.List;
import java.util.Queue;
import java.util.TimeZone;
import java.util.UUID;

/**
 * Drives a direct BLE connection to the smartwatch (MoYoung/Da Fit protocol, variant V2),
 * independent of the Da Fit app. The command frame format and characteristics used here were
 * confirmed live against a real ZL54CJ and ZL02CPRO with a throwaway probe app before this was
 * written - see {@code E:\mentenaz\watch-research\NOTES.md} for the full research trail.
 *
 * <p>This class only moves raw bytes across the wire; interpreting command bytes and building
 * request frames belongs to the {@code watch_protocol} Rust crate on the other side of the JNI
 * boundary, same as how IME text handling is split between this app and {@link GpuiActivity}.
 */
public final class WatchBle {
    private static final String TAG = "MentenazWatchBle";

    private static final UUID SERVICE_FEEA = UUID.fromString("0000feea-0000-1000-8000-00805f9b34fb");
    private static final UUID CHAR_FEE1 = UUID.fromString("0000fee1-0000-1000-8000-00805f9b34fb"); // status, notify
    private static final UUID CHAR_FEE2 = UUID.fromString("0000fee2-0000-1000-8000-00805f9b34fb"); // write commands
    private static final UUID CHAR_FEE3 = UUID.fromString("0000fee3-0000-1000-8000-00805f9b34fb"); // command replies, notify
    private static final UUID SERVICE_BATTERY = UUID.fromString("0000180f-0000-1000-8000-00805f9b34fb");
    private static final UUID CHAR_BATTERY_LEVEL = UUID.fromString("00002a19-0000-1000-8000-00805f9b34fb");
    private static final UUID CCCD = UUID.fromString("00002902-0000-1000-8000-00805f9b34fb");

    private static final int PERMISSION_REQUEST_CODE = 7342;
    private static final String PREFS_NAME = "watch_ble";
    private static final String PREF_LAST_MAC = "last_mac";

    private static final String[] BLE_PERMISSIONS = {
        Manifest.permission.BLUETOOTH_CONNECT,
        Manifest.permission.BLUETOOTH_SCAN,
    };

    /** How long to wait before retrying after an unexpected disconnect (not one we asked for). */
    private static final long RECONNECT_DELAY_MS = 5000;

    private static Context appContext;
    private static WeakReference<Activity> activityRef = new WeakReference<>(null);
    private static BluetoothGatt gatt;
    private static BluetoothGattCharacteristic fee2;
    private static BluetoothLeScanner scanner;
    private static Runnable pendingAction;
    private static final android.os.Handler mainHandler =
        new android.os.Handler(android.os.Looper.getMainLooper());
    private static Runnable pendingReconnect;
    private static boolean userInitiatedDisconnect;

    /** Called once from {@link GpuiActivity#onCreate}. */
    public static void init(Activity activity) {
        appContext = activity.getApplicationContext();
        activityRef = new WeakReference<>(activity);
    }

    private static boolean hasBlePermissions() {
        for (String permission : BLE_PERMISSIONS) {
            if (appContext.checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED) {
                return false;
            }
        }
        return true;
    }

    /**
     * Runs `action` once `BLUETOOTH_CONNECT`/`BLUETOOTH_SCAN` are both granted, requesting them
     * first if needed and resuming via {@link #onPermissionResult} once the user answers -
     * rather than letting a BLE call throw a `SecurityException`, which crashes the app outright
     * instead of just failing the call (confirmed the hard way).
     */
    private static void runWithBlePermissions(Runnable action) {
        if (appContext == null) {
            Log.e(TAG, "called before init(activity)");
            nativeBleDisconnected();
            return;
        }
        if (hasBlePermissions()) {
            action.run();
            return;
        }
        Activity activity = activityRef.get();
        if (activity == null) {
            Log.e(TAG, "Need to request BLE permissions but the Activity is gone");
            nativeBleDisconnected();
            return;
        }
        pendingAction = action;
        activity.requestPermissions(BLE_PERMISSIONS, PERMISSION_REQUEST_CODE);
    }

    /**
     * Called from {@link GpuiActivity#onRequestPermissionsResult} once the user has answered
     * the BLE permission prompt. Resumes whatever call triggered it, if any, or drops it if the
     * user denied any of the permissions.
     */
    public static void onPermissionResult(boolean granted) {
        Runnable action = pendingAction;
        pendingAction = null;
        if (action == null) return;
        if (granted) {
            action.run();
        } else {
            Log.w(TAG, "BLE permissions denied");
            nativeBleDisconnected();
        }
    }

    // BluetoothGatt only allows one operation (descriptor write / characteristic read/write) in
    // flight at a time; queue them and only issue the next one once a callback fires for the
    // previous one. Firing them all at once silently drops all but the first - confirmed the
    // hard way in the probe app this was ported from.
    private static final Queue<Runnable> ops = new ArrayDeque<>();
    private static boolean opInFlight = false;

    private WatchBle() {}

    private static void enqueue(Runnable op) {
        ops.add(op);
        drain();
    }

    private static void drain() {
        if (opInFlight) return;
        Runnable op = ops.poll();
        if (op == null) return;
        opInFlight = true;
        op.run();
    }

    private static void opFinished() {
        opInFlight = false;
        drain();
    }

    /**
     * Called from Rust once at startup. Reconnects to whichever watch was last successfully
     * connected to (saved in {@link #onServicesDiscovered} once `FEEA` is actually found, not
     * just on every connection attempt), if any. No-op if none is remembered yet.
     */
    @SuppressWarnings("unused")
    public static void tryReconnectLastDevice() {
        if (appContext == null) {
            Log.e(TAG, "tryReconnectLastDevice() called before init(activity)");
            return;
        }
        String mac = lastMacPrefs().getString(PREF_LAST_MAC, null);
        if (mac != null) {
            connect(mac);
        }
    }

    private static SharedPreferences lastMacPrefs() {
        return appContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE);
    }

    /**
     * Called from Rust to get the device's current UTC offset in seconds, for building the
     * `SET_TIMEZONE` command frame. Rust has no portable way to read the local timezone on
     * Android itself, so this stays on the Java side, same as the SharedPreferences-backed
     * last-MAC lookup above.
     */
    @SuppressWarnings("unused")
    public static int getTimezoneOffsetSeconds() {
        return TimeZone.getDefault().getOffset(System.currentTimeMillis()) / 1000;
    }

    /** Called from Rust to start a connection to the watch at this MAC address. */
    @SuppressWarnings("unused")
    public static void connect(String mac) {
        if (gatt != null) {
            Log.w(TAG, "connect() called while already connected/connecting; ignoring");
            return;
        }
        stopScan();
        runWithBlePermissions(() -> doConnect(mac));
    }

    private static void doConnect(String mac) {
        userInitiatedDisconnect = false;
        BluetoothManager manager = appContext.getSystemService(BluetoothManager.class);
        BluetoothAdapter adapter = manager != null ? manager.getAdapter() : null;
        if (adapter == null || !adapter.isEnabled()) {
            Log.e(TAG, "Bluetooth adapter unavailable or disabled");
            nativeBleDisconnected();
            // No BluetoothGatt ever got created, so onConnectionStateChange will never fire to
            // schedule a retry itself - without this, a retry landing while Bluetooth happens
            // to still be off would give up permanently instead of continuing to retry
            // (confirmed the hard way: toggling Bluetooth off then back on past the retry delay
            // left it stuck disconnected).
            scheduleReconnect(mac);
            return;
        }
        BluetoothDevice device = adapter.getRemoteDevice(mac);
        gatt = device.connectGatt(appContext, false, callback);
    }

    private static void scheduleReconnect(String mac) {
        if (userInitiatedDisconnect) return;
        Log.i(TAG, "Retrying in " + RECONNECT_DELAY_MS + "ms");
        cancelPendingReconnect();
        pendingReconnect = () -> {
            pendingReconnect = null;
            connect(mac);
        };
        mainHandler.postDelayed(pendingReconnect, RECONNECT_DELAY_MS);
    }

    /**
     * Called from Rust to start scanning for nearby BLE devices. Every result (not just the
     * watch - there's no reliable way to filter by the FEEA service at scan time, since the
     * watch advertises it as Service Data rather than in the Service UUID list ScanFilter
     * matches against) is reported through {@link #nativeBleDeviceFound}; it's up to whoever is
     * picking a device to recognize their own watch by name.
     */
    @SuppressWarnings("unused")
    public static void startScan() {
        runWithBlePermissions(WatchBle::doStartScan);
    }

    private static void doStartScan() {
        BluetoothManager manager = appContext.getSystemService(BluetoothManager.class);
        BluetoothAdapter adapter = manager != null ? manager.getAdapter() : null;
        if (adapter == null || !adapter.isEnabled()) {
            Log.e(TAG, "Bluetooth adapter unavailable or disabled");
            return;
        }
        scanner = adapter.getBluetoothLeScanner();
        if (scanner == null) {
            Log.e(TAG, "BluetoothLeScanner unavailable");
            return;
        }
        ScanSettings settings = new ScanSettings.Builder()
            .setScanMode(ScanSettings.SCAN_MODE_LOW_LATENCY)
            .build();
        scanner.startScan(List.of(), settings, scanCallback);
    }

    /** Called from Rust to stop an in-progress scan. Harmless if none is running. */
    @SuppressWarnings("unused")
    public static void stopScan() {
        if (scanner != null) {
            scanner.stopScan(scanCallback);
            scanner = null;
        }
    }

    private static final ScanCallback scanCallback = new ScanCallback() {
        @Override
        public void onScanResult(int callbackType, ScanResult result) {
            BluetoothDevice device = result.getDevice();
            String name = device.getName();
            nativeBleDeviceFound(name != null ? name : "", device.getAddress());
        }

        @Override
        public void onScanFailed(int errorCode) {
            Log.e(TAG, "BLE scan failed: errorCode=" + errorCode);
        }
    };

    /** Called from Rust to end the connection and reset state. Will not auto-reconnect. */
    @SuppressWarnings("unused")
    public static void disconnect() {
        userInitiatedDisconnect = true;
        cancelPendingReconnect();
        ops.clear();
        opInFlight = false;
        fee2 = null;
        if (gatt != null) {
            gatt.disconnect();
            gatt.close();
            gatt = null;
        }
    }

    private static void cancelPendingReconnect() {
        if (pendingReconnect != null) {
            mainHandler.removeCallbacks(pendingReconnect);
            pendingReconnect = null;
        }
    }

    /**
     * Called from Rust to write a complete command frame (as built by
     * {@code watch_protocol::build_frame}) to the watch. No-op if {@code fee2} hasn't been
     * discovered yet (i.e. before {@link #nativeBleReady} fires).
     */
    @SuppressWarnings("unused")
    public static void sendFrame(byte[] frame) {
        BluetoothGatt g = gatt;
        BluetoothGattCharacteristic ch = fee2;
        if (g == null || ch == null) {
            Log.w(TAG, "sendFrame() called before the watch is ready; dropping frame");
            return;
        }
        enqueue(() -> {
            ch.setWriteType(BluetoothGattCharacteristic.WRITE_TYPE_NO_RESPONSE);
            ch.setValue(frame);
            if (!g.writeCharacteristic(ch)) {
                Log.w(TAG, "writeCharacteristic rejected");
                opFinished();
            }
        });
    }

    private static final BluetoothGattCallback callback = new BluetoothGattCallback() {
        @Override
        public void onConnectionStateChange(BluetoothGatt g, int status, int newState) {
            if (newState == BluetoothProfile.STATE_CONNECTED) {
                g.discoverServices();
            } else if (newState == BluetoothProfile.STATE_DISCONNECTED) {
                String mac = g.getDevice().getAddress();
                fee2 = null;
                g.close();
                gatt = null;
                nativeBleDisconnected();
                scheduleReconnect(mac);
            }
        }

        @Override
        public void onServicesDiscovered(BluetoothGatt g, int status) {
            if (status != BluetoothGatt.GATT_SUCCESS) {
                Log.e(TAG, "Service discovery failed: status=" + status);
                nativeBleDisconnected();
                return;
            }
            BluetoothGattService service = g.getService(SERVICE_FEEA);
            if (service == null) {
                Log.e(TAG, "FEEA service not found - is this the right device?");
                nativeBleDisconnected();
                return;
            }
            List<UUID> toSubscribe = List.of(CHAR_FEE1, CHAR_FEE3);
            for (UUID uuid : toSubscribe) {
                BluetoothGattCharacteristic ch = service.getCharacteristic(uuid);
                if (ch == null) continue;
                BluetoothGattDescriptor cccd = ch.getDescriptor(CCCD);
                if (cccd == null) continue;
                enqueue(() -> {
                    g.setCharacteristicNotification(ch, true);
                    cccd.setValue(BluetoothGattDescriptor.ENABLE_NOTIFICATION_VALUE);
                    if (!g.writeDescriptor(cccd)) {
                        Log.w(TAG, "writeDescriptor rejected for " + ch.getUuid());
                        opFinished();
                    }
                });
            }
            fee2 = service.getCharacteristic(CHAR_FEE2);
            if (fee2 == null) {
                Log.e(TAG, "fee2 (write) characteristic not found");
                nativeBleDisconnected();
                return;
            }
            lastMacPrefs().edit().putString(PREF_LAST_MAC, g.getDevice().getAddress()).apply();
            nativeBleReady();

            // Battery is standard GATT, not part of the FEEA command protocol - best-effort,
            // since not every watch necessarily exposes it the same way.
            BluetoothGattService batteryService = g.getService(SERVICE_BATTERY);
            BluetoothGattCharacteristic batteryLevel = batteryService != null
                ? batteryService.getCharacteristic(CHAR_BATTERY_LEVEL)
                : null;
            if (batteryLevel != null) {
                BluetoothGattDescriptor cccd = batteryLevel.getDescriptor(CCCD);
                if (cccd != null) {
                    enqueue(() -> {
                        g.setCharacteristicNotification(batteryLevel, true);
                        cccd.setValue(BluetoothGattDescriptor.ENABLE_NOTIFICATION_VALUE);
                        if (!g.writeDescriptor(cccd)) {
                            Log.w(TAG, "writeDescriptor rejected for battery level");
                            opFinished();
                        }
                    });
                }
                enqueue(() -> {
                    if (!g.readCharacteristic(batteryLevel)) {
                        Log.w(TAG, "readCharacteristic rejected for battery level");
                        opFinished();
                    }
                });
            }
        }

        @Override
        public void onDescriptorWrite(BluetoothGatt g, BluetoothGattDescriptor descriptor, int status) {
            opFinished();
        }

        @Override
        public void onCharacteristicWrite(BluetoothGatt g, BluetoothGattCharacteristic ch, int status) {
            opFinished();
        }

        @Override
        public void onCharacteristicRead(BluetoothGatt g, BluetoothGattCharacteristic ch, byte[] value, int status) {
            if (status == BluetoothGatt.GATT_SUCCESS && CHAR_BATTERY_LEVEL.equals(ch.getUuid())
                && value.length > 0) {
                nativeBleBatteryLevel(value[0] & 0xFF);
            }
            opFinished();
        }

        @Override
        public void onCharacteristicChanged(BluetoothGatt g, BluetoothGattCharacteristic ch, byte[] value) {
            if (CHAR_FEE3.equals(ch.getUuid()) || CHAR_FEE1.equals(ch.getUuid())) {
                nativeBleNotify(value);
            } else if (CHAR_BATTERY_LEVEL.equals(ch.getUuid()) && value.length > 0) {
                nativeBleBatteryLevel(value[0] & 0xFF);
            }
        }
    };

    /** Called once `fee2` is ready to accept writes - the first point {@link #sendFrame} works. */
    private static native void nativeBleReady();

    /** Called on disconnection, or any failure before a usable connection was established. */
    private static native void nativeBleDisconnected();

    /** Called with the raw bytes of every notification from `fee1`/`fee3`. */
    private static native void nativeBleNotify(byte[] data);

    /** Called for every BLE advertisement seen during a scan started by {@link #startScan}. */
    private static native void nativeBleDeviceFound(String name, String mac);

    /** Called with the battery level (0-100) whenever it's read or changes. */
    private static native void nativeBleBatteryLevel(int percent);
}
