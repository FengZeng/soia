package com.soia.player

import org.junit.Assert.assertEquals
import org.junit.Test

class SystemBarsTest {
    @Test
    fun onlyAutomaticThemeFollowsNightMode() {
        assertEquals(R.color.soia_light, systemBarBackground("system", false))
        assertEquals(R.color.soia_dark, systemBarBackground("system", true))
        for (night in listOf(false, true)) {
            assertEquals(R.color.soia_light, systemBarBackground("light", night))
            assertEquals(R.color.soia_dark, systemBarBackground("dark", night))
            assertEquals(R.color.soia_graphite, systemBarBackground("graphite", night))
            assertEquals(R.color.soia_graphite, systemBarBackground("unknown", night))
        }
    }
}
