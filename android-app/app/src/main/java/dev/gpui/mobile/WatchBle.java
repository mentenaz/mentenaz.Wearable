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
import android.content.Context;
import android.content.pm.PackageManager;
import android.util.Log;
import java.lang.ref.WeakReference;
import java.util.ArrayDeque;
import java.util.List;
import java.util.Queue;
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
    private static final UUID CCCD = UUID.fromString("00002902-0000-1000-8000-00805f9b34fb");

    private static final int PERMISSION_REQUEST_CODE = 7342;

    private static Context appContext;
    private static WeakReference<Activity> activityRef = new WeakReference<>(null);
    private static BluetoothGatt gatt;
    private static BluetoothGattCharacteristic fee2;
    private static String pendingMac;

    /** Called once from {@link GpuiActivity#onCreate}. */
    public static void init(Activity activity) {
        appContext = activity.getApplicationContext();
        activityRef = new WeakReference<>(activity);
    }

    /**
     * Called from {@link GpuiActivity#onRequestPermissionsResult} once the user has answered
     * the `BLUETOOTH_CONNECT` prompt. Resumes whatever {@link #connect} call triggered it, if
     * any, or drops it if the user denied the permission.
     */
    public static void onPermissionResult(boolean granted) {
        String mac = pendingMac;
        pendingMac = null;
        if (mac == null) return;
        if (granted) {
            doConnect(mac);
        } else {
            Log.w(TAG, "BLUETOOTH_CONNECT denied; cannot connect to the watch");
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
     * Called from Rust to start a connection to the watch at this MAC address. Requests the
     * `BLUETOOTH_CONNECT` runtime permission first if it hasn't been granted yet, and resumes
     * via {@link #onPermissionResult} once the user answers, rather than letting
     * {@code connectGatt} throw a `SecurityException` (confirmed the hard way: it crashes the
     * app outright, it doesn't just fail the call).
     */
    @SuppressWarnings("unused")
    public static void connect(String mac) {
        if (gatt != null) {
            Log.w(TAG, "connect() called while already connected/connecting; ignoring");
            return;
        }
        if (appContext == null) {
            Log.e(TAG, "connect() called before init(activity)");
            nativeBleDisconnected();
            return;
        }
        boolean hasPermission = appContext.checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT)
            == PackageManager.PERMISSION_GRANTED;
        if (hasPermission) {
            doConnect(mac);
            return;
        }
        Activity activity = activityRef.get();
        if (activity == null) {
            Log.e(TAG, "Need to request BLUETOOTH_CONNECT but the Activity is gone");
            nativeBleDisconnected();
            return;
        }
        pendingMac = mac;
        activity.requestPermissions(
            new String[] {Manifest.permission.BLUETOOTH_CONNECT},
            PERMISSION_REQUEST_CODE
        );
    }

    private static void doConnect(String mac) {
        BluetoothManager manager = appContext.getSystemService(BluetoothManager.class);
        BluetoothAdapter adapter = manager != null ? manager.getAdapter() : null;
        if (adapter == null || !adapter.isEnabled()) {
            Log.e(TAG, "Bluetooth adapter unavailable or disabled");
            nativeBleDisconnected();
            return;
        }
        BluetoothDevice device = adapter.getRemoteDevice(mac);
        gatt = device.connectGatt(appContext, false, callback);
    }

    /** Called from Rust to end the connection and reset state. */
    @SuppressWarnings("unused")
    public static void disconnect() {
        ops.clear();
        opInFlight = false;
        fee2 = null;
        if (gatt != null) {
            gatt.disconnect();
            gatt.close();
            gatt = null;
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
                fee2 = null;
                nativeBleDisconnected();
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
            nativeBleReady();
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
        public void onCharacteristicChanged(BluetoothGatt g, BluetoothGattCharacteristic ch, byte[] value) {
            if (CHAR_FEE3.equals(ch.getUuid()) || CHAR_FEE1.equals(ch.getUuid())) {
                nativeBleNotify(value);
            }
        }
    };

    /** Called once `fee2` is ready to accept writes - the first point {@link #sendFrame} works. */
    private static native void nativeBleReady();

    /** Called on disconnection, or any failure before a usable connection was established. */
    private static native void nativeBleDisconnected();

    /** Called with the raw bytes of every notification from `fee1`/`fee3`. */
    private static native void nativeBleNotify(byte[] data);
}
