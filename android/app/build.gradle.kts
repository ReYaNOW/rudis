import org.gradle.api.DefaultTask
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.TaskAction
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
}

abstract class CopyBundledFontsTask : DefaultTask() {
    @get:InputFile
    abstract val sourceFont: RegularFileProperty

    @get:OutputDirectory
    abstract val outputDir: DirectoryProperty

    @TaskAction
    fun copyFont() {
        val dest = outputDir.get().file("fonts/Inter-Regular.otf").asFile
        dest.parentFile.mkdirs()
        sourceFont.get().asFile.copyTo(dest, overwrite = true)
    }
}

android {
    namespace = "dev.rudis.app"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.rudis.app"
        minSdk = 30
        targetSdk = 35
        versionCode = 3
        versionName = "0.3.1"

        ndk {
            abiFilters += "arm64-v8a"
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

androidComponents {
    onVariants { variant ->
        val capName = variant.name.replaceFirstChar { it.uppercase() }
        val copyTask = tasks.register<CopyBundledFontsTask>("copyBundledFonts$capName") {
            sourceFont.set(rootProject.file("../crates/rudis-text/fonts/Inter-Regular.otf"))
        }
        variant.sources.assets?.addGeneratedSourceDirectory(
            copyTask,
            CopyBundledFontsTask::outputDir,
        )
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
