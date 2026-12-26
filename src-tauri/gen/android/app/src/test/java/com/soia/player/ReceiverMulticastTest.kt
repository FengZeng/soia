package com.soia.player

import org.junit.Assert.assertEquals
import org.junit.Test

class ReceiverMulticastTest {
    private var acquired = 0
    private var released = 0
    private val multicast = ReceiverMulticast(2L) {
        acquired++
        AutoCloseable { released++ }
    }

    @Test
    fun requiresCurrentListenerAndWifi() {
        multicast.network(available = true, wireless = true)
        multicast.listening(1L, true)
        assertEquals(0, acquired)
        multicast.listening(2L, true)
        multicast.listening(2L, true)
        assertEquals(1, acquired)
        multicast.network(available = true, wireless = false)
        assertEquals(1, released)
        multicast.network(available = true, wireless = true)
        assertEquals(2, acquired)
        multicast.listening(2L, false)
        multicast.listening(2L, false)
        assertEquals(2, released)
    }

    @Test
    fun losingForegroundReleasesImmediatelyAndRequiresFreshAcknowledgement() {
        repeat(10) { index ->
            multicast.network(available = true, wireless = true)
            assertEquals(index, acquired)
            multicast.listening(2L, true)
            multicast.network(available = false, wireless = false)
            multicast.listening(2L, true)
            assertEquals(index + 1, acquired)
            assertEquals(acquired, released)
        }
    }
}
