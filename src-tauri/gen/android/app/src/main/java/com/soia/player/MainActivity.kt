package com.soia.player

import android.content.Context
import android.graphics.Color
import android.graphics.SurfaceTexture
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.Surface
import android.view.TextureView
import android.view.ViewGroup
import android.view.WindowManager
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.annotation.Keep
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import kotlin.concurrent.thread

@Keep
class MainActivity : TauriActivity() {
    private var videoSurface: VideoTextureView? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        // WryActivity starts the Rust application in super.onCreate.
        try {
            nativeRegisterApplicationContext(applicationContext)
        } catch (error: IllegalStateException) {
            Log.e("Soia", "Failed to initialize FFmpeg's Android context", error)
        }
        super.onCreate(savedInstanceState)
    }

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)

        // Wry calls setContentView after this hook. Add the video layer to the
        // same content frame without detaching the WebView and losing its focus.
        webView.post {
            val container = webView.parent as? ViewGroup ?: return@post
            val video = VideoTextureView(this)
            videoSurface = video
            video.surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                private lateinit var surface: Surface

                override fun onSurfaceTextureAvailable(texture: SurfaceTexture, width: Int, height: Int) {
                    surface = Surface(texture)
                    nativeOnSurfaceCreated(surface)
                    nativeOnSurfaceChanged(width, height)
                }

                override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, width: Int, height: Int) {
                    nativeOnSurfaceChanged(width, height)
                }

                override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
                    setScreenAwake(false)
                    // Retain both objects until mpv has stopped using this exact Surface.
                    // Waiting for the decoder on the UI thread can block Activity teardown.
                    val old = surface
                    thread(name = "soia-detach-video") {
                        nativeOnSurfaceDestroyed(old)
                        old.release()
                        texture.release()
                    }
                    return false
                }

                override fun onSurfaceTextureUpdated(texture: SurfaceTexture) = Unit
            }
            webView.setBackgroundColor(Color.TRANSPARENT)
            val matchParent = ViewGroup.LayoutParams.MATCH_PARENT
            val layer = FrameLayout(this).apply {
                setBackgroundColor(Color.BLACK)
                addView(video, FrameLayout.LayoutParams(matchParent, matchParent, Gravity.CENTER))
            }
            container.addView(layer, 0, ViewGroup.LayoutParams(matchParent, matchParent))
        }
    }

    private external fun nativeRegisterApplicationContext(context: Context)
    private external fun nativeOnSurfaceCreated(surface: Surface)
    private external fun nativeOnSurfaceChanged(width: Int, height: Int)
    private external fun nativeOnSurfaceDestroyed(surface: Surface)

    fun setVideoState(width: Int, height: Int, rotation: Int, playing: Boolean) {
        val video = videoSurface ?: return
        video.setVideoLayout(width, height, rotation)
        setScreenAwake(playing && video.isAvailable)
    }

    private fun setScreenAwake(awake: Boolean) {
        val flag = WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON
        window.setFlags(if (awake) flag else 0, flag)
    }

    // Rust dispatches this JNI call on Wry's UI thread.
    fun setImmersiveMode(enabled: Boolean) {
        WindowCompat.setDecorFitsSystemWindows(window, !enabled)
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        val bars = WindowInsetsCompat.Type.systemBars()
        if (enabled) {
            controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(bars)
        } else {
            controller.show(bars)
        }
    }
}
