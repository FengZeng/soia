import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

android {
    compileSdk = 36
    namespace = "com.soia.player"
    defaultConfig {
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "com.soia.player"
        minSdk = 24
        targetSdk = 34
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "1.0")
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "true"
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("*/arm64-v8a/*.so")
                jniLibs.keepDebugSymbols.add("*/armeabi-v7a/*.so")
                jniLibs.keepDebugSymbols.add("*/x86/*.so")
                jniLibs.keepDebugSymbols.add("*/x86_64/*.so")
            }
        }
        getByName("release") {
            isMinifyEnabled = true
            proguardFiles(
                *fileTree(".") { include("**/*.pro") }
                    .plus(getDefaultProguardFile("proguard-android-optimize.txt"))
                    .toList().toTypedArray()
            )
        }
    }
    packaging {
        jniLibs {
            useLegacyPackaging = true
        }
    }
    kotlinOptions {
        jvmTarget = "1.8"
    }
    buildFeatures {
        buildConfig = true
    }
    sourceSets {
        getByName("main") {
            jniLibs.setSrcDirs(listOf("../../../libs/mpv/android"))
        }
    }
    // Older setup scripts copied the entire runtime into Tauri's output directory.
    // Only package the app library from there, even on an incremental build.
    productFlavors.forEach { flavor ->
        buildTypes.forEach { type ->
            val variant = flavor.name + type.name.replaceFirstChar { it.uppercase() }
            val suffix = variant.replaceFirstChar { it.uppercase() }
            val output = layout.buildDirectory.dir("rustJniLibs/$variant")
            val stage = tasks.register<Sync>("stage${suffix}RustLibrary") {
                dependsOn("rustBuild$suffix")
                from("src/main/jniLibs") { include("*/libsoia_lib.so") }
                into(output)
            }
            sourceSets.maybeCreate(variant).jniLibs.srcDir(output)
            tasks.matching { it.name == "merge${suffix}JniLibFolders" }.configureEach {
                dependsOn(stage)
                inputs.dir(output)
            }
        }
    }
}

rust {
    // Run pnpm beside package.json so Gradle uses the project's Tauri CLI.
    rootDirRel = "../../../../"
}

dependencies {
    implementation("androidx.webkit:webkit:1.6.1")
    implementation("androidx.appcompat:appcompat:1.6.1")
    implementation("com.google.android.material:material:1.8.0")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = "tauri.build.gradle.kts")
