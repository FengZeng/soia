package com.soia.player

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.net.Inet4Address
import java.util.concurrent.atomic.AtomicLong

// All state transitions are on the UI thread. A callback queued before
// unregisterNetworkCallback must not revive an old Activity or network.
internal class CastReceiverNetwork(
    context: Context,
    private val report: (Long, Boolean, String, Int) -> Unit
) {
    private companion object {
        val owners = AtomicLong()
    }

    private val owner = owners.incrementAndGet()
    private val main = Handler(Looper.getMainLooper())
    private val manager = context.getSystemService(ConnectivityManager::class.java)
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var resumed = false
    private var surface = false
    private val multicast = ReceiverMulticast(owner) {
        val wifi = checkNotNull(context.getSystemService(WifiManager::class.java))
        val lock = wifi.createMulticastLock("Soia:DLNA")
        lock.setReferenceCounted(false)
        lock.acquire()
        AutoCloseable { if (lock.isHeld) lock.release() }
    }

    fun resume() {
        if (resumed) return
        resumed = true
        val observer = object : ConnectivityManager.NetworkCallback() {
            private fun changed() {
                main.post { if (callback === this) refresh() }
            }

            override fun onAvailable(network: Network) = changed()
            override fun onLost(network: Network) = changed()
            override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) = changed()
            override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = changed()
        }
        try {
            val request = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
                .build()
            manager.registerNetworkCallback(request, observer)
            callback = observer
        } catch (error: RuntimeException) {
            Log.w("Soia", "Cannot observe LAN changes", error)
        }
        refresh()
    }

    fun pause() {
        if (!resumed) return
        resumed = false
        refresh()
        val old = callback ?: return
        callback = null
        runCatching { manager.unregisterNetworkCallback(old) }
            .onFailure { Log.w("Soia", "Cannot remove LAN callback", it) }
    }

    fun surfaceAvailable(available: Boolean) {
        surface = available
        refresh()
    }

    fun listening(activity: Long, active: Boolean) = multicast.listening(activity, active)

    @Suppress("DEPRECATION")
    private fun refresh() {
        var wifi = false
        var address = ""
        var prefix = 0
        if (resumed && surface) {
            try {
                // Also support Wi-Fi with no internet route and wired Android TV.
                val active = manager.activeNetwork
                for (network in manager.allNetworks.sortedByDescending { it == active }) {
                    val caps = manager.getNetworkCapabilities(network) ?: continue
                    if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)) continue
                    val wireless = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                    if (!wireless && !caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) continue
                    val link = manager.getLinkProperties(network)?.linkAddresses?.firstOrNull {
                        it.address is Inet4Address && it.address.isSiteLocalAddress
                    } ?: continue
                    address = link.address.hostAddress ?: continue
                    prefix = link.prefixLength
                    wifi = wireless
                    break
                }
            } catch (error: SecurityException) {
                Log.w("Soia", "Cannot inspect LAN address", error)
            }
        }
        multicast.network(address.isNotEmpty(), wifi)
        report(owner, resumed && surface, address, prefix)
    }
}

// The system lock is only needed when both the UI and Rust agree the
// current Activity is receiving on a wireless interface.
internal class ReceiverMulticast(private val owner: Long, private val acquire: () -> AutoCloseable) {
    private var available = false
    private var wifi = false
    private var running = false
    private var lock: AutoCloseable? = null

    fun network(available: Boolean, wireless: Boolean) {
        this.available = available
        wifi = wireless
        if (!available) running = false
        update()
    }

    fun listening(activity: Long, active: Boolean) {
        if (activity != owner || !available) return
        running = active
        update()
    }

    private fun update() {
        try {
            if (wifi && running) {
                if (lock == null) lock = acquire()
            } else {
                lock?.close()
                lock = null
            }
        } catch (error: RuntimeException) {
            Log.w("Soia", "Cannot update DLNA multicast lock", error)
        }
    }
}
