package com.soia.player

import android.content.res.Configuration
import android.graphics.Color
import android.os.Build
import android.view.View
import android.view.Window
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

internal class SystemBars(private val window: Window, private val content: View) {
    private val controller = WindowCompat.getInsetsController(window, window.decorView)
    private val defaultBehavior = controller.systemBarsBehavior
    private var theme = "graphite"
    private var immersive = false

    init {
        // The content background extends behind both transparent bars. Only
        // the WebView and video layer move inside the safe area.
        WindowCompat.setDecorFitsSystemWindows(window, false)
        ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
            val safeArea = WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime()
            val padding = insets.getInsets(if (immersive) safeArea else safeArea or WindowInsetsCompat.Type.systemBars())
            view.setPadding(padding.left, padding.top, padding.right, padding.bottom)
            WindowInsetsCompat.CONSUMED
        }
        updateAppearance()
        ViewCompat.requestApplyInsets(content)
    }

    fun setTheme(name: String) {
        if (theme == name) return
        theme = name
        updateAppearance()
    }

    fun setImmersive(enabled: Boolean) {
        immersive = enabled
        updateAppearance()
        val bars = WindowInsetsCompat.Type.systemBars()
        if (enabled) {
            controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(bars)
        } else {
            controller.systemBarsBehavior = defaultBehavior
            controller.show(bars)
        }
        ViewCompat.requestApplyInsets(content)
    }

    fun updateAppearance() {
        val night = content.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK ==
            Configuration.UI_MODE_NIGHT_YES
        val background = systemBarBackground(theme, night)
        val light = !immersive && background == R.color.soia_light
        content.setBackgroundColor(if (immersive) Color.BLACK else content.context.getColor(background))
        controller.isAppearanceLightStatusBars = light
        controller.isAppearanceLightNavigationBars = light
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) {
            // API 24–25 always draw white navigation buttons.
            @Suppress("DEPRECATION")
            window.navigationBarColor = if (light) content.context.getColor(R.color.soia_graphite) else Color.TRANSPARENT
        }
    }
}

// Match --app-bg in app-theme.css, including the default before settings load.
internal fun systemBarBackground(theme: String, night: Boolean): Int = when (theme) {
    "light" -> R.color.soia_light
    "dark" -> R.color.soia_dark
    "system" -> if (night) R.color.soia_dark else R.color.soia_light
    else -> R.color.soia_graphite
}
