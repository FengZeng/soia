package com.soia.player

import android.content.Context
import android.view.TextureView
import kotlin.math.roundToInt

// mediacodec_embed delivers unrotated frames. Rotate the texture around its
// center so the WebView and controls keep their normal orientation.
internal class VideoTextureView(context: Context) : TextureView(context) {
    private var videoWidth = 0
    private var videoHeight = 0

    fun setVideoLayout(width: Int, height: Int, degrees: Int) {
        // Keep the Surface attached while the window shows its themed background
        // on startup, or black between files, until a frame is available.
        alpha = if (width > 0 && height > 0) 1f else 0f
        if (width == videoWidth && height == videoHeight && rotation == degrees.toFloat()) return
        videoWidth = width
        videoHeight = height
        rotation = degrees.toFloat()
        requestLayout()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        val (width, height) = fitVideoSize(measuredWidth, measuredHeight, videoWidth, videoHeight, rotation.toInt())
        setMeasuredDimension(width, height)
    }
}

// Measure the texture before View rotation, using the full window on each layout.
internal fun fitVideoSize(width: Int, height: Int, videoWidth: Int, videoHeight: Int, rotation: Int = 0): Pair<Int, Int> {
    if (width <= 0 || height <= 0 || videoWidth <= 0 || videoHeight <= 0) return width to height
    val swap = rotation == 90 || rotation == 270
    val maxWidth = if (swap) height else width
    val maxHeight = if (swap) width else height
    val scale = minOf(maxWidth.toDouble() / videoWidth, maxHeight.toDouble() / videoHeight)
    return (videoWidth * scale).roundToInt().coerceAtLeast(1) to
        (videoHeight * scale).roundToInt().coerceAtLeast(1)
}
