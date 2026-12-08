plugins {
    id("com.android.application")
}

android {
    namespace = "dev.gpui.mobile"
    compileSdk = 36

    defaultConfig {
        // Its own id, so it installs beside the trial app. The Java package stays
        // dev.gpui.mobile, which the native function names depend on.
        applicationId = "com.mentenaz.wearable"
        minSdk = 26
        targetSdk = 36

        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs")
        }
    }
}
