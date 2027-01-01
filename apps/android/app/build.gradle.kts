plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// The TV app is part of each nanoctl release and carries its version.
val release = Regex("(?m)^version = \"(\\d+)\\.(\\d+)\\.(\\d+)(?:-[a-z]+\\.(\\d+))?\"")
    .find(rootDir.resolve("../../crates/nanoctl-agent/Cargo.toml").readText())!!
val (major, minor, patch) = release.destructured.toList().take(3).map(String::toInt)
// Previews come before the finished version: 3.1.0-alpha.11 is 3010011 and 3.1.0 is 3010099.
val preview = release.groupValues[4].toIntOrNull() ?: 99

android {
    namespace = "ai.nanoctl.tv"
    compileSdk = 35
    buildToolsVersion = "35.0.0"
    defaultConfig {
        applicationId = "ai.nanoctl.tv"
        minSdk = 29
        targetSdk = 35
        versionCode = major * 1_000_000 + minor * 10_000 + patch * 100 + preview
        versionName = release.value.substringAfter('"').removeSuffix("\"")
    }
    signingConfigs {
        // Android only installs an update that has the same key. CI gets that key from a secret.
        getByName("debug") {
            System.getenv("NANOCTL_ANDROID_KEYSTORE")?.let { storeFile = file(it) }
        }
    }
    buildTypes {
        release {
            // Sideloaded preview. A store build needs its own key.
            signingConfig = signingConfigs.getByName("debug")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
}

dependencies {
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517") // Android only has a stub outside a device.
}
