import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val copyBundledFonts by tasks.registering(Copy::class) {
    from(rootProject.file("../crates/rudis-text/fonts/Inter-Regular.otf")) {
        into("fonts")
    }
    into(layout.buildDirectory.dir("generated/rudisAssets"))
}

android {
    namespace = "dev.rudis.app"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.rudis.app"
        minSdk = 30
        targetSdk = 35
        versionCode = 1
        versionName = "0.2.1"

        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    sourceSets {
        getByName("main") {
            assets.srcDir(copyBundledFonts)
        }
    }

    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            // Sign local release APKs with debug key for direct adb install during development.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

dependencies {
    implementation("io.livekit:livekit-android:2.32.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.1")
    testImplementation("junit:junit:4.13.2")
}
