package com.soia.player

import org.junit.Assert.assertEquals
import org.junit.Test

class VideoTextureViewTest {
    @Test
    fun fitsTheTextureBeforeApplyingRotation() {
        assertEquals(1920 to 1080, fitVideoSize(1080, 2400, 1920, 1080, 90))
        assertEquals(1080 to 608, fitVideoSize(2400, 1080, 1920, 1080, 270))
        assertEquals(1080 to 608, fitVideoSize(1080, 2400, 1920, 1080, 180))
    }

    @Test
    fun fitsDisplayPixelsWithinTheCurrentWindow() {
        assertEquals(1080 to 608, fitVideoSize(1080, 2400, 1920, 1080))
        assertEquals(1920 to 1080, fitVideoSize(2400, 1080, 1920, 1080))
        assertEquals(608 to 1080, fitVideoSize(2400, 1080, 1080, 1920))
        assertEquals(1080 to 810, fitVideoSize(1080, 2400, 640, 480))
    }

    @Test
    fun usesAvailableSpaceUntilVideoMetadataArrives() {
        assertEquals(1080 to 2400, fitVideoSize(1080, 2400, 0, 0))
        assertEquals(0 to 0, fitVideoSize(0, 0, 1920, 1080))
    }
}
