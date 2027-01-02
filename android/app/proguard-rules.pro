# Rudis native JNI entrypoints (Kotlin -> Rust)
-keep class dev.rudis.app.NativeBridge {
    native <methods>;
    public static <methods>;
}

# Rust -> Kotlin JNI callback bridges (cached in crates/rudis-android/src/jni_entry.rs)
-keep class dev.rudis.app.KeystoreBridge {
    public static void saveSecret(android.content.Context, java.lang.String, byte[]);
    public static byte[] loadSecret(android.content.Context, java.lang.String);
    public static void deleteSecret(android.content.Context, java.lang.String);
}
-keep class dev.rudis.app.KeystoreCorruptedException
-keep class dev.rudis.app.KeystoreUnavailableException

-keep class dev.rudis.app.NotificationBridge {
    public static void notifyMessage(android.content.Context, java.lang.String, java.lang.String, java.lang.String);
    public static void startRingtone(android.content.Context, java.lang.String, java.lang.String);
    public static void stopRingtone(android.content.Context);
    public static void playMessageSound(android.content.Context);
    public static void setUnreadBadge(android.content.Context, int);
    public static void playMuteSound(android.content.Context);
    public static void playUnmuteSound(android.content.Context);
    public static void playDeafenSound(android.content.Context);
    public static void playUndeafenSound(android.content.Context);
    public static void playCallJoinSound(android.content.Context);
    public static void playCallLeaveSound(android.content.Context);
}

-keep class dev.rudis.app.CallMediaBridge {
    public static void joinRoom(android.content.Context, java.lang.String);
    public static void refreshToken(android.content.Context, long, java.lang.String, java.lang.String, java.lang.String);
    public static void leaveRoom(android.content.Context, long);
    public static void setMicMuted(android.content.Context, long, boolean);
    public static void setCameraEnabled(android.content.Context, long, boolean, java.lang.String);
    public static void switchCamera(android.content.Context, long, java.lang.String);
    public static void setAudioOutput(android.content.Context, java.lang.String);
    public static void setPlayoutVolumes(android.content.Context, long, java.lang.String);
    public static java.lang.String listAudioOutputsJson(android.content.Context);
    public static void setNetworkProfile(android.content.Context, long, java.lang.String, java.lang.String, boolean);
    public static void setRemoteTrackSubscription(android.content.Context, long, java.lang.String, java.lang.String, boolean, java.lang.String, boolean);
    public static void publishData(android.content.Context, long, java.lang.String, byte[], boolean, java.lang.String);
}

-keep class dev.rudis.app.HostShellBridge {
    public static void setNetworkCallbackActive(android.content.Context, boolean);
    public static void clearUploadCache(android.content.Context);
}

-keep class dev.rudis.app.EmojiBridge {
    public static byte[] raster(java.lang.String, int);
}

# Activity render wake callback invoked from Rust UiWaker via JNI
-keep class dev.rudis.app.MainActivity {
    public void requestRender();
}

# Unexported ContentProvider referenced from AndroidManifest.xml
-keep class dev.rudis.app.FilesProvider {
    public <init>();
}

# LiveKit Android SDK and WebRTC JNI / reflection classes
-keep class livekit.org.webrtc.** { *; }
-keep class io.livekit.android.** { *; }
-dontwarn livekit.org.webrtc.**
-dontwarn io.livekit.android.**
