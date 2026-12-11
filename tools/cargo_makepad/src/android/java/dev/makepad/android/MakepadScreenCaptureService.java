package dev.makepad.android;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.util.DisplayMetrics;
import java.lang.ref.WeakReference;

/** One consent grant, one projection, one owned capture thread and latest image. */
public final class MakepadScreenCaptureService extends Service {
    private static final String CHANNEL = "makepad-screen-capture";
    private static final String STOP = "dev.makepad.android.STOP_SCREEN_CAPTURE";
    private static final int NOTIFICATION = 0x4d53;
    // Accessed only on Android's main looper. Never retain an Activity.
    private static WeakReference<MakepadScreenCaptureService> current = new WeakReference<>(null);
    private static long cancelledThrough;
    private static long queuedRequest;

    private final Handler main = new Handler(Looper.getMainLooper());
    private HandlerThread thread;
    private Handler capture;
    private long requestId;
    private int maxWidth, maxHeight, fps, density;
    private boolean destroyed, reported;
    private volatile boolean cleaned;
    private int terminalState = 1;
    private String terminalMessage = "";
    // The following resources/state are owned by the capture looper.
    private MediaProjection projection;
    private VirtualDisplay display;
    private ImageReader reader;
    private boolean stopped;
    private long lastFrameNs;
    private int width, height;

    public static void startAfterConsent(Activity activity, Intent intent) {
        queuedRequest = intent.getLongExtra("request", 0);
        try {
            if (Build.VERSION.SDK_INT >= 26) activity.startForegroundService(intent);
            else activity.startService(intent);
        } catch (RuntimeException error) { queuedRequest = 0; throw error; }
    }

    public static void stopForRequest(Context context, long id) {
        // Callers are Activity main-looper operations.
        cancelledThrough = Math.max(cancelledThrough, id);
        MakepadScreenCaptureService service = current.get();
        if (service != null && service.requestId == id) service.stopCapture(1, "");
        else if (queuedRequest != id) MakepadNative.onScreenCaptureState(id, 1, "");
    }

    private final MediaProjection.Callback projectionCallback = new MediaProjection.Callback() {
        @Override public void onStop() { finishCapture(1, "Screen sharing stopped by Android"); }
        // Intentionally no @Override: the tool's Java compile SDK is API 33.
        // Android 14+ invokes this matching virtual method when content resizes.
        public void onCapturedContentResize(int w, int h) {
            if (!stopped && display != null && w > 0 && h > 0) {
                try { resize(w, h); }
                catch (RuntimeException e) { finishCapture(3, "Cannot resize screen capture: " + e.getClass().getSimpleName()); }
            }
        }
    };

    @Override public IBinder onBind(Intent intent) { return null; }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null) { stopSelf(startId); return START_NOT_STICKY; }
        if (STOP.equals(intent.getAction())) {
            if (intent.getLongExtra("request", 0) == requestId) stopCapture(1, "");
            else if (requestId == 0) stopSelf(startId);
            return START_NOT_STICKY;
        }
        long nextId = intent.getLongExtra("request", 0);
        if (queuedRequest == nextId) queuedRequest = 0;
        if (requestId != 0) {
            MakepadNative.onScreenCaptureState(nextId, 3, "Screen sharing is already active");
            return START_NOT_STICKY;
        }
        requestId = nextId;
        maxWidth = intent.getIntExtra("width", 0);
        maxHeight = intent.getIntExtra("height", 0);
        fps = intent.getIntExtra("fps", 0);
        Intent grant = intent.getParcelableExtra("grant");
        if (requestId <= cancelledThrough || requestId <= 0 || grant == null || maxWidth < 1 || maxWidth > 1920
                || maxHeight < 1 || maxHeight > 1920 || fps < 1 || fps > 30) {
            cleaned = true;
            terminalMessage = "Screen capture cancelled";
            stopSelf(startId);
            return START_NOT_STICKY;
        }
        current = new WeakReference<>(this);
        try {
            NotificationManager manager = (NotificationManager)getSystemService(NOTIFICATION_SERVICE);
            if (Build.VERSION.SDK_INT >= 26) manager.createNotificationChannel(
                new NotificationChannel(CHANNEL, "Screen sharing", NotificationManager.IMPORTANCE_LOW));
            Intent stop = new Intent(this, MakepadScreenCaptureService.class).setAction(STOP).putExtra("request", requestId);
            PendingIntent stopIntent = PendingIntent.getService(this, 0, stop,
                PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
            Notification.Builder notice = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL) : new Notification.Builder(this);
            notice.setSmallIcon(android.R.drawable.ic_menu_camera).setContentTitle("Screen sharing is active")
                .setContentText("Tap Stop to end screen sharing").setOngoing(true)
                .addAction(android.R.drawable.ic_menu_close_clear_cancel, "Stop", stopIntent);
            if (Build.VERSION.SDK_INT >= 29) startForeground(NOTIFICATION, notice.build(),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
            else startForeground(NOTIFICATION, notice.build());
            thread = new HandlerThread("MakepadScreenCapture");
            thread.start();
            capture = new Handler(thread.getLooper());
            final Intent consent = grant;
            capture.post(() -> startCapture(consent));
        } catch (RuntimeException e) {
            terminalState = 3;
            terminalMessage = "Cannot start screen capture: " + e.getClass().getSimpleName();
            cleaned = capture == null;
            stopSelf(startId);
        }
        return START_NOT_STICKY;
    }

    private void startCapture(Intent consent) {
        if (stopped) return;
        try {
            MediaProjectionManager manager = (MediaProjectionManager)getSystemService(MEDIA_PROJECTION_SERVICE);
            projection = manager.getMediaProjection(Activity.RESULT_OK, consent);
            if (projection == null) throw new IllegalStateException("No projection grant");
            projection.registerCallback(projectionCallback, capture);
            DisplayMetrics metrics = getResources().getDisplayMetrics();
            density = Math.max(1, metrics.densityDpi);
            int[] size = boundedSize(metrics.widthPixels, metrics.heightPixels);
            width = size[0]; height = size[1];
            reader = newReader(width, height);
            // A grant is consumed exactly once; resizing reuses this display.
            display = projection.createVirtualDisplay("Makepad screen capture", width, height, density,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, reader.getSurface(), null, capture);
            if (display == null) throw new IllegalStateException("No virtual display");
            MakepadNative.onScreenCaptureState(requestId, 0, "");
        } catch (RuntimeException e) {
            finishCapture(3, "Screen capture failed: " + e.getClass().getSimpleName());
        }
    }

    private int[] boundedSize(int w, int h) {
        if (w <= 0 || h <= 0) throw new IllegalArgumentException("Empty capture size");
        double scale = Math.min(1.0, Math.min((double)maxWidth / w, (double)maxHeight / h));
        return new int[]{Math.max(1, (int)Math.floor(w * scale)), Math.max(1, (int)Math.floor(h * scale))};
    }

    private ImageReader newReader(int w, int h) {
        ImageReader result = ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 2);
        result.setOnImageAvailableListener(source -> {
            if (stopped || source != reader) return;
            try (Image image = source.acquireLatestImage()) {
                if (image == null || stopped || source != reader) return;
                long now = SystemClock.elapsedRealtimeNanos();
                if (lastFrameNs != 0 && now - lastFrameNs < 1_000_000_000L / fps) return;
                Image.Plane[] planes = image.getPlanes();
                if (planes.length != 1 || planes[0].getPixelStride() != 4) {
                    finishCapture(3, "Unsupported screen image layout"); return;
                }
                lastFrameNs = now;
                MakepadNative.onScreenCaptureFrame(requestId, image.getWidth(), image.getHeight(),
                    now, planes[0].getRowStride(), planes[0].getBuffer());
            } catch (IllegalStateException e) {
                if (!stopped) finishCapture(3, "Screen image reader was closed");
            }
        }, capture);
        return result;
    }

    private void resize(int w, int h) {
        int[] size = boundedSize(w, h);
        if (size[0] == width && size[1] == height) return;
        ImageReader next = newReader(size[0], size[1]);
        ImageReader previous = reader;
        try {
            display.setSurface(null);
            display.resize(size[0], size[1], density);
            display.setSurface(next.getSurface());
            reader = next; width = size[0]; height = size[1];
            previous.close();
        } catch (RuntimeException e) { next.close(); throw e; }
    }

    private void stopCapture(int state, String message) {
        if (capture != null) capture.post(() -> finishCapture(state, message));
        else { terminalState = state; terminalMessage = message; cleaned = true; stopSelf(); }
    }

    private void finishCapture(int state, String message) {
        if (stopped) return;
        stopped = true;
        terminalState = state; terminalMessage = message;
        if (display != null) {
            try { display.release(); } catch (RuntimeException ignored) { }
            display = null;
        }
        if (reader != null) {
            try { reader.setOnImageAvailableListener(null, null); reader.close(); } catch (RuntimeException ignored) { }
            reader = null;
        }
        if (projection != null) {
            try { projection.unregisterCallback(projectionCallback); projection.stop(); } catch (RuntimeException ignored) { }
            projection = null;
        }
        cleaned = true;
        main.post(() -> {
            if (destroyed) reportTerminal();
            else { stopForeground(true); stopSelf(); }
        });
        // The final looper operation owns cleanup; no work can survive this.
        if (thread != null) thread.quitSafely();
    }

    @Override public void onDestroy() {
        destroyed = true;
        if (current.get() == this) current = new WeakReference<>(null);
        if (cleaned || capture == null) reportTerminal();
        else capture.post(() -> finishCapture(terminalState, terminalMessage));
        stopForeground(true);
        super.onDestroy();
    }

    private void reportTerminal() {
        if (!reported) {
            reported = true;
            MakepadNative.onScreenCaptureState(requestId, terminalState, terminalMessage);
        }
    }
}
