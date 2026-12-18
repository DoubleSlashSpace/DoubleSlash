package com.doubleslash.client

import android.Manifest
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.SystemClock
import androidx.core.content.ContextCompat
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import com.doubleslash.client.ui.AvatarArt
import com.doubleslash.client.ui.RoomListOrder
import com.doubleslash.client.ui.listOrderKey
import com.doubleslash.client.ui.groupRoomsByNode
import com.doubleslash.client.ui.moveNodeInOrder
import com.doubleslash.client.ui.moveRoomInOrder
import com.doubleslash.client.ui.parseAvatarSvg
import com.doubleslash.client.ui.parseRoomListOrder
import com.doubleslash.client.ui.roomOrderWithMode
import com.doubleslash.client.ui.toJson
import com.doubleslash.client.ui.withNodeCollapsed
import com.doubleslash.client.ui.withRoomPinToggled
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.add
import java.util.Locale
import kotlin.math.roundToInt
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray

/** Where the user is in the app. */
sealed interface Screen {
    data object Unlock : Screen
    /** Shown after unlock until [Legal.TERMS_VERSION] has been accepted. */
    data object Terms : Screen
    data object Home : Screen
    data class Chat(val peer: Peer) : Screen
    data class RoomChat(val room: Room) : Screen
    data class Settings(val section: SettingsSection = SettingsSection.IDENTITY) : Screen
    /** A supernode's in-app portal, rendered in a WebView. */
    data class Portal(
        val supernodeId: String,
        val label: String,
        /** Where closing it goes: Settings, or the Rooms list it was opened from. */
        val back: Screen = Settings(),
    ) : Screen
}

/** Which list the home screen is showing. */
enum class HomeTab { PEERS, ROOMS }

enum class SettingsSection(val title: String) {
    IDENTITY("Identity"), AUDIO("Audio"), ABOUT("About")
}

/** Phase of a direct call. */
enum class CallPhase { INCOMING, OUTGOING, ACTIVE }

data class CallState(
    val peerId: String,
    val peerLabel: String,
    val phase: CallPhase,
    val muted: Boolean = false,
)

/**
 * The room voice is live in.
 *
 * Held apart from [Screen.RoomChat] because the two are independent: voice
 * keeps running while the user reads another room, or no room at all. Carrying
 * the name means the persistent rail can say *which* room is live without
 * looking it up in a list that may not contain it any more.
 */
data class VoiceRoom(
    val supernodeId: String,
    val roomId: String,
    val roomName: String,
) {
    /** Key into [AppState.roomVoiceRosters] / [AppState.roomTextRosters]. */
    val rosterKey: String get() = rosterMapKey(supernodeId, roomId)
}

data class AppState(
    val screen: Screen = Screen.Unlock,
    val busy: Boolean = false,
    /** True while a stored key is being tried, so the prompt does not flash. */
    val autoUnlocking: Boolean = false,
    /** True when a key is stored and this launch skipped the passphrase. */
    val stayUnlocked: Boolean = false,
    val error: String? = null,
    val notice: String? = null,
    val identity: IdentityInfo = IdentityInfo(),
    val peers: List<Peer> = emptyList(),
    val blockedPeople: List<BlockedPerson> = emptyList(),
    /** Known supernodes — the hosts a new room can be created on. */
    val supernodes: List<Peer> = emptyList(),
    val rooms: List<Room> = emptyList(),
    /** The supernodes heading [rooms] in the Rooms list, one per cluster. */
    val roomNodes: List<RoomNodeInfo> = emptyList(),
    val messages: List<ChatMessage> = emptyList(),
    val connectionMode: ConnectionMode = ConnectionMode.OFFLINE,
    /**
     * Peers the list shows as online — the union of [directPeers] and
     * [relayPresentPeers], never assigned directly.
     */
    val onlinePeers: Set<String> = emptySet(),
    /** Peers with a live direct QUIC session. */
    val directPeers: Set<String> = emptySet(),
    /**
     * Peers whose relayed presence announce is still fresh.
     *
     * Separate from [directPeers] because a relay-only pair — both behind
     * CGNAT — never gets a direct session, and the dot has to light anyway.
     * Kept apart so losing one source does not clear a peer the other still
     * vouches for.
     */
    val relayPresentPeers: Set<String> = emptySet(),
    /** Supernodes with a live session; our own row shows online while any is. */
    val connectedSupernodes: Set<String> = emptySet(),
    /** Other devices signed in as us that are online now. */
    val ownDevicesOnline: Int = 0,
    val inviteUrl: String? = null,
    /**
     * QR rows for [inviteUrl]. Null while they are still being built.
     * Empty means the link does not fit in one symbol.
     */
    val inviteQr: List<String>? = null,
    val tab: HomeTab = HomeTab.PEERS,
    /** Live messages for the room currently open. Not persisted anywhere. */
    val roomMessages: List<RoomMessage> = emptyList(),
    /**
     * Unread inbound text for rooms with message alerts on, keyed by room id.
     *
     * Counts messages that arrived while that room was not on screen. Opening
     * the room or muting it clears the entry. Messages already in history when
     * alerts are turned on are not counted.
     */
    val roomUnread: Map<String, Int> = emptyMap(),
    /**
     * Voice participants in the open room, by peer id.
     *
     * The voice rail only. A text-only subscriber never appears here, so this
     * must not be used for a "members" count - see [roomChatMembers].
     */
    val roomMembers: List<String> = emptyList(),
    /**
     * Everyone in the open room: voice participants plus text subscribers.
     *
     * This is the supernode's `chat_members` (its full key-group roster) and
     * is what the desktop's text member panel shows. The room header counts
     * this, not [roomMembers], or a peer reading the room without joining
     * voice is invisible in the count.
     */
    val roomChatMembers: List<String> = emptyList(),
    /** True once the supernode has admitted us to the open room. */
    val roomJoined: Boolean = false,
    /**
     * Voice rosters for every room we hear about, keyed `"supernodeId:roomId"`.
     *
     * Kept per node and unioned for display: a cluster hosts one logical room
     * on several members, so each node knows only the peers attached to it.
     * The supernode id is stored without base64 padding, and a new snapshot
     * drops the other spelling of that same node.
     */
    val roomVoiceRosters: Map<String, List<String>> = emptyMap(),
    /** Chat rosters (participants + text subscribers), keyed the same way. */
    val roomTextRosters: Map<String, List<String>> = emptyMap(),
    /**
     * Live transport stats per supernode, keyed by [videoKey] of the session id.
     *
     * The desktop draws the same sample as a ping on the node and in the open
     * room. A direct peer's sample is [peerStats], so a person cannot occupy
     * a supernode's ping.
     */
    val nodeStats: Map<String, NodeConnectionStats> = emptyMap(),
    /**
     * Live transport stats for a direct QUIC session, keyed by [videoKey].
     *
     * A relayed peer has no sample of their own: the core only measures the
     * supernode carrying them. Their ping is that node's [nodeStats].
     */
    val peerStats: Map<String, NodeConnectionStats> = emptyMap(),
    /** The one direct call in progress, if any. */
    val call: CallState? = null,
    /** Show rooms the user hid. Off by default, matching the desktop sidebar. */
    val showHiddenRooms: Boolean = false,
    /** Show blocked peers, which the Peers list hides by default as the desktop's does. */
    val showBlockedPeers: Boolean = false,
    /** True while capturing and sending audio into the open room. */
    val roomVoiceActive: Boolean = false,
    /**
     * The room voice is live in, independent of what is on screen.
     *
     * `null` when not in room voice. [roomVoiceActive] tracks the same thing
     * as a boolean for the call sites that only need "is voice on"; this
     * carries the identity the persistent rail needs.
     */
    val voiceRoom: VoiceRoom? = null,
    /** Voice is playing out of the loudspeaker rather than the earpiece. */
    val speakerphone: Boolean = false,
    /** A wired/Bluetooth headset is attached, so it outranks [speakerphone]. */
    val headsetAttached: Boolean = false,
    /** Local mute, shared by direct calls and room voice. */
    val muted: Boolean = false,
    /** True while the local camera is capturing and sending. */
    val videoActive: Boolean = false,
    /**
     * Peers whose camera is on, by [videoKey]. From `peer_video_state`, which
     * carries the sender's `public_id` for a direct call as well as a room.
     */
    val streamingPeers: Set<String> = emptySet(),
    /**
     * Peers whose video the user opened from the voice rail or call card.
     *
     * Opt-in, as on the desktop: nothing is decoded — and in a room, nothing is
     * even forwarded to this phone — for a peer who is not in here. Spelled the
     * way the roster or peer list spells them, because that is the id the
     * supernode matches subscriptions against.
     */
    val watchedVideo: List<String> = emptyList(),
    /** Latest decoded frame size per watched peer, by [videoKey], for aspect ratio. */
    val videoSizes: Map<String, VideoSize> = emptyMap(),
    /** Watched peers whose frames stopped arriving, by [videoKey]. */
    val stalledVideo: Set<String> = emptySet(),
    /** An inbound file offer waiting on accept or decline. */
    val fileOffer: FileOffer? = null,
    /** Live transfers by id, for the progress line and its rate. */
    val transfers: Map<String, LiveTransfer> = emptyMap(),
    /**
     * Size and name from the offer, including our own send. Kept across a
     * retryable stall so the rate can be measured when bytes move again.
     */
    val transferFacts: Map<String, TransferFacts> = emptyMap(),
    /**
     * Interrupted transfers whose partial is still stored, by id, with the
     * reason to show beside Retry. Cleared when bytes move again.
     */
    val fileRetries: Map<String, String> = emptyMap(),
    /** The most recent completed download, offered for saving out. */
    val savedFile: SavedFile? = null,
    /** Device-local preferences. */
    val prefs: Prefs = Prefs(),
    /** Parsed identicons by peer id. Built once per peer, then reused. */
    val avatars: Map<String, AvatarArt> = emptyMap(),
    /** Known supernodes, for the management screen. */
    val supernodeInfo: List<SupernodeInfo> = emptyList(),
    /**
     * Room members' offers to become trusted peers, oldest first. Only the
     * first is shown; the rest wait their turn rather than replacing it.
     */
    val trustOffers: List<TrustOffer> = emptyList(),
    /**
     * Our trust invites this session, by [videoKey] of the member:
     * `"pending"` or `"sent"`. Only there so the member menu does not offer a
     * second invite to someone with one waiting.
     */
    val trustInvites: Map<String, String> = emptyMap(),
    /**
     * Who in the voice session is talking right now, by [videoKey], ourselves
     * included. From the call controller's speaking edges, so the Rooms tree
     * can ring a speaker the way the desktop's does.
     */
    val speakingPeers: Set<String> = emptySet(),
    /**
     * This listener's mute and volume per member, by [videoKey]. Never sent to
     * the member; lives for the session, as the desktop's does until saved.
     */
    val peerAudio: Map<String, PeerAudioPref> = emptyMap(),
)

/** One member as this listener hears them: muted for me, and how loud (0-200). */
data class PeerAudioPref(val muted: Boolean = false, val volume: Int = 100)

/** A room member asked to become trusted peers; accepting redeems [inviteUrl]. */
data class TrustOffer(
    val senderId: String,
    /** The name they gave themselves — a claim, not an identity. */
    val handle: String,
    val roomId: String,
    val inviteUrl: String,
    val receivedAtMs: Long,
)

/**
 * The trusted peer a room member is, or `null`.
 *
 * Room membership alone never makes someone a peer: this only says whether the
 * member menu can open a chat, or must offer an invite instead. Matched on
 * either spelling, as [roomSenderName] does.
 */
internal fun AppState.trustedPeer(memberId: String): Peer? {
    if (isIdentityBlocked(memberId)) return null
    val bare = memberId.trimEnd('=')
    return peers.firstOrNull {
        !it.blocked && !it.revoked && !it.isSupernode &&
            (it.identityPub.trimEnd('=') == bare || it.peerId == memberId)
    }
}

internal fun AppState.isIdentityBlocked(id: String): Boolean {
    val publicId = peers.firstOrNull { it.peerId == id }?.identityPub ?: id
    return blockedPeople.any { it.publicId.trimEnd('=') == publicId.trimEnd('=') } ||
        peers.any { it.blocked && (it.peerId == id || it.identityPub.trimEnd('=') == publicId.trimEnd('=')) }
}

/**
 * People a room invite can be bound to.
 *
 * The desktop's "Invite Contact to Room" lists the peer model, which is
 * everyone who is not a supernode. Blocked and revoked contacts stay out:
 * the Peers list hides them, and a grant should not go to someone cut off.
 */
internal fun List<Peer>.inviteContacts(): List<Peer> =
    filter { !it.blocked && !it.revoked && !it.isSupernode }

/**
 * Update one presence source and recompute [AppState.onlinePeers] from all of
 * them.
 *
 * The union is derived here rather than assigned at each call site so the dot
 * cannot drift from its sources — the bug this replaced was a direct
 * disconnect clearing a peer that the relay still reported as up.
 */
internal fun AppState.withPresence(
    direct: Set<String> = directPeers,
    relay: Set<String> = relayPresentPeers,
    connectionMode: ConnectionMode = this.connectionMode,
): AppState = copy(
    directPeers = direct,
    relayPresentPeers = relay,
    onlinePeers = direct + relay,
    connectionMode = connectionMode,
)

/** A decoded picture's size, in pixels. */
data class VideoSize(val width: Int, val height: Int)

/**
 * The spelling video state is keyed by.
 *
 * Room ids reach the client padded on some paths and unpadded on others, and
 * the native render registry compares them unpadded; so does this.
 */
internal fun String.videoKey(): String = trimEnd('=')

/**
 * Whether [peerId]'s camera is on.
 *
 * A room roster id is the sender's `public_id`, which is what camera state is
 * keyed by. A direct call is keyed by the hex peer-store id instead, so that
 * one is bridged through the peer list.
 */
internal fun AppState.cameraOn(peerId: String): Boolean {
    if (peerId.videoKey() in streamingPeers) return true
    val pub = peers.firstOrNull { it.peerId == peerId }?.identityPub ?: return false
    return pub.videoKey() in streamingPeers
}

/** Whether the user opened [peerId]'s video. */
internal fun AppState.watching(peerId: String): Boolean =
    watchedVideo.any { it.videoKey() == peerId.videoKey() }

/**
 * Whether a `"supernodeId:roomId"` roster key is [roomId] on a node in [scope].
 *
 * The supernode id is base64url and carries no `':'`, so everything after the
 * first one is the room id. [scope] holds unpadded ids.
 */
private fun rosterKeyIn(key: String, roomId: String, scope: Set<String>): Boolean =
    key.substringAfter(':', "") == roomId && key.substringBefore(':').trimEnd('=') in scope

/**
 * Headcount for one room across the nodes of one cluster ([scope]).
 *
 * A peer that is multi-homed appears in two nodes' rosters, so this unions ids
 * rather than summing counts - summing would report two people where there is
 * one.
 */
internal fun Map<String, List<String>>.roomHeadcount(roomId: String, scope: Set<String>): Int =
    roomMembersUnion(roomId, scope).size

/**
 * Everyone one room's rosters list, across the nodes of its cluster ([scope]).
 *
 * A cluster homes a room on several members and each node's roster names only
 * its own attachments, so reading the roster of the node *we* joined through
 * misses anyone attached elsewhere. For the voice strip that meant a peer
 * streaming via another member had no tile to draw into: "Watch video" took
 * effect and nothing appeared. Nodes outside the cluster are left out: every
 * supernode hosts `default`, and an unrelated node's public room listed its
 * people under ours. Deduplicated across padding spellings, keeping the first
 * spelling seen, since that is what subscriptions are matched on.
 */
internal fun Map<String, List<String>>.roomMembersUnion(roomId: String, scope: Set<String>): List<String> =
    entries.asSequence()
        .filter { rosterKeyIn(it.key, roomId, scope) }
        .flatMap { it.value.asSequence() }
        .distinctBy { it.videoKey() }
        .toList()

/** Everyone [room]'s rosters list, across its own cluster. */
internal fun Map<String, List<String>>.roomMembersUnion(room: Room): List<String> =
    roomMembersUnion(room.roomId, room.rosterScope)

/**
 * The nodes whose rosters describe [voice]'s room: the listed room's cluster,
 * else the Rooms-list node that has its host as a member, else its host alone.
 */
internal fun AppState.rosterScope(voice: VoiceRoom): Set<String> {
    val host = voice.supernodeId.trimEnd('=')
    rooms.firstOrNull { it.roomId == voice.roomId && host in it.rosterScope }
        ?.let { return it.rosterScope }
    roomNodes.firstOrNull { node -> (node.members + node.nodeId).any { it.trimEnd('=') == host } }
        ?.let { node ->
            return (node.members + node.nodeId).map { it.trimEnd('=') }.filter { it.isNotEmpty() }.toSet() + host
        }
    return setOf(host)
}

/** Whether [voice] is [room]'s voice: the same room id on the same cluster. */
internal fun VoiceRoom?.isVoiceOf(room: Room): Boolean =
    this != null && roomId == room.roomId && supernodeId.trimEnd('=') in room.rosterScope

/**
 * Whether [room] is the room an event names.
 *
 * Room ids are unique except the built-in `default`, which every cluster
 * hosts. A `default` event matches only when its supernode is in this room's
 * cluster, so a sibling-delivered frame still belongs here and another
 * cluster's public room does not. Any other room matches on id alone.
 */
internal fun isRoomEvent(room: Room, roomId: String, supernodeId: String): Boolean {
    if (room.roomId != roomId) return false
    if (roomId != "default") return true
    val host = supernodeId.trimEnd('=')
    return host.isNotEmpty() && host in room.rosterScope
}

/**
 * The room list's current copy of [open].
 *
 * The room screen keeps the [Room] it captured when it opened. A later
 * `room.list` can learn a sibling that copy never had. The key is the host
 * and the room id, so a different cluster's `default` stays a different room.
 */
internal fun resolveOpenRoom(open: Room, rooms: List<Room>): Room =
    rooms.firstOrNull { it.key == open.key } ?: open

/** [isRoomEvent] against the latest listed copy of the open room. */
internal fun eventMatchesOpenRoom(
    open: Room,
    rooms: List<Room>,
    roomId: String,
    supernodeId: String,
): Boolean = isRoomEvent(resolveOpenRoom(open, rooms), roomId, supernodeId)

/**
 * Rooms after a `cluster_members` event.
 *
 * [members] are the reporting node's siblings and omit [supernodeId]. A room
 * gains those ids when its cluster already names the reporting node or one of
 * the siblings. Every id the room already listed stays, including the host.
 * Rooms of another cluster stay as they are.
 */
internal fun roomsWithClusterMembers(
    rooms: List<Room>,
    supernodeId: String,
    members: List<String>,
): List<Room> {
    if (supernodeId.isBlank()) return rooms
    val learned = (listOf(supernodeId) + members).filter { it.isNotBlank() }
    val learnedBare = learned.mapTo(HashSet()) { it.trimEnd('=') }
    return rooms.map { room ->
        if (room.rosterScope.none { it in learnedBare }) {
            room
        } else {
            val have = room.cluster.mapTo(HashSet()) { it.trimEnd('=') }
            val extra = learned.filter { it.trimEnd('=') !in have }
            if (extra.isEmpty()) room else room.copy(cluster = room.cluster + extra)
        }
    }
}

/**
 * The listed room a notification should open.
 *
 * [supernodeId] is the node that delivered the message. For `default` it
 * selects that cluster's copy, including a sibling of the row. An origin that
 * matches no listed room is left unresolved. With no origin, a single listed
 * room of that id is unambiguous.
 */
internal fun roomForAlert(rooms: List<Room>, roomId: String, supernodeId: String): Room? {
    rooms.firstOrNull { isRoomEvent(it, roomId, supernodeId) }?.let { return it }
    if (roomId == "default" && supernodeId.isNotBlank()) return null
    return rooms.filter { it.roomId == roomId }.singleOrNull()
}

/**
 * Key for one node's roster of [roomId].
 *
 * A padded and an unpadded supernode id are the same node. Room ids are hex
 * and supernode ids are base64url, so the first `:` splits them.
 */
internal fun rosterMapKey(supernodeId: String, roomId: String): String =
    "${supernodeId.trimEnd('=')}:$roomId"

/**
 * Store [members] for one node, replacing either padding spelling of that node.
 *
 * A later snapshot that arrives under the other spelling must not leave the
 * previous list in the union. Two different nodes that both host the room
 * stay, because a cluster reports each attachment separately.
 */
internal fun Map<String, List<String>>.withNodeRoster(
    supernodeId: String,
    roomId: String,
    members: List<String>,
): Map<String, List<String>> {
    val key = rosterMapKey(supernodeId, roomId)
    val bare = supernodeId.trimEnd('=')
    val kept = filterKeys { existing ->
        val node = existing.substringBefore(':')
        val room = existing.substringAfter(':', "")
        room != roomId || node.trimEnd('=') != bare
    }
    return kept + (key to members)
}

/**
 * One supernode's latest transport sample.
 *
 * Thresholds match the desktop connection chip: no sample is [LinkQuality.NONE],
 * loss above 4% or ping above 300 ms is bad, loss above 1.5% or ping above
 * 150 ms is fair, and anything measured under that is good.
 */
data class NodeConnectionStats(
    val rttMs: Double = 0.0,
    val packetLossPct: Double = 0.0,
    val jitterMs: Double = 0.0,
    val relay: Boolean = false,
    val bandwidthKbps: Double = 0.0,
) {
    val quality: LinkQuality
        get() = when {
            rttMs <= 0 -> LinkQuality.NONE
            packetLossPct > 4 || rttMs > 300 -> LinkQuality.BAD
            packetLossPct > 1.5 || rttMs > 150 -> LinkQuality.FAIR
            else -> LinkQuality.GOOD
        }

    val pingLabel: String get() = "${rttMs.roundToInt()} ms"

    /** The desktop node tooltip, for the row's spoken description. */
    fun tooltip(): String {
        val loss = String.format(Locale.US, "%.1f", packetLossPct)
        return "Ping: ${rttMs.roundToInt()} ms\nPacket loss: $loss% · Jitter: ${jitterMs.roundToInt()} ms"
    }

    /** Path the desktop room panel names: QUIC when the relay session is up. */
    val pathLabel: String get() = if (relay) "QUIC" else "WS only"

    /**
     * The desktop stats panel's quality word.
     *
     * Excellent is under 80 ms, 0.5% loss, and 15 ms of jitter. Good is under
     * 150 ms, 1.5%, and 25 ms. Fair is under 300 ms, 4%, and 50 ms. Anything
     * past that is poor. These cuts are separate from [quality], which only
     * colors the ping.
     */
    val qualityTierLabel: String
        get() = when {
            rttMs < 80 && packetLossPct < 0.5 && jitterMs < 15 -> "Excellent"
            rttMs < 150 && packetLossPct < 1.5 && jitterMs < 25 -> "Good"
            rttMs < 300 && packetLossPct < 4.0 && jitterMs < 50 -> "Fair"
            else -> "Poor"
        }
}

enum class LinkQuality { NONE, GOOD, FAIR, BAD }

/**
 * How this phone reaches one peer.
 *
 * Direct is a live QUIC session with that peer. Relayed means no such
 * session, and a supernode is what is carrying them. Direct wins when both
 * are true, matching the core's path choice.
 */
internal enum class PeerRoute { DIRECT, RELAYED }

/**
 * The path line and the sample behind its ping.
 *
 * [stats] is omitted until a round trip has been measured, so a quiet sample
 * cannot draw a fake `0 ms`. For [PeerRoute.RELAYED], [stats] is the
 * supporting supernode's sample and [via] is that node's name.
 */
internal data class PeerLink(
    val route: PeerRoute,
    val stats: NodeConnectionStats? = null,
    val via: String = "",
) {
    val routeLabel: String
        get() = when (route) {
            PeerRoute.DIRECT -> "Direct"
            PeerRoute.RELAYED -> if (via.isBlank()) "Relayed" else "Relayed · $via"
        }
}

/**
 * The `connection_stats` event: `peer_id` plus a `stats` object.
 *
 * Direct peers and supernodes emit the same event. The caller files a
 * supernode under [AppState.nodeStats] and a known peer under [AppState.peerStats].
 */
internal fun JsonObject.connectionStats(): Pair<String, NodeConnectionStats>? {
    val body = this["stats"] as? JsonObject ?: return null
    val peerId = stringOrEmpty("peer_id").ifEmpty { body.stringOrEmpty("peer_id") }
    if (peerId.isEmpty()) return null
    return peerId to NodeConnectionStats(
        rttMs = body.number("rtt_ms"),
        packetLossPct = body.number("packet_loss_pct"),
        jitterMs = body.number("jitter_ms"),
        relay = body.boolean("relay", false),
        bandwidthKbps = body.number("bandwidth_kbps"),
    )
}

/** Lowest measured ping among [ids], once [connected]. A silent sample is omitted. */
internal fun AppState.statsAmong(ids: Iterable<String>, connected: Boolean): NodeConnectionStats? {
    if (!connected) return null
    return ids.asSequence()
        .map { it.videoKey() }
        .filter { it.isNotEmpty() }
        .mapNotNull { nodeStats[it] }
        .filter { it.rttMs > 0 }
        .minByOrNull { it.rttMs }
}

internal fun AppState.statsForNode(node: RoomNodeInfo): NodeConnectionStats? =
    statsAmong(node.members + node.nodeId, node.isConnected(connectedSupernodes))

internal fun AppState.statsForRoom(room: Room): NodeConnectionStats? {
    val node = roomNodes.firstOrNull { candidate ->
        val ids = (candidate.members + candidate.nodeId).map { it.videoKey() }
        room.listNodeId.videoKey() in ids || room.supernodeId.videoKey() in ids
    }
    if (node != null) return statsForNode(node)
    return statsAmong(listOf(room.supernodeId), room.supernodeId.videoKey() in connectedSupernodes)
}

internal fun AppState.statsForSupernode(node: SupernodeInfo): NodeConnectionStats? =
    statsAmong(
        node.clusterMembers + listOf(node.identityPub, node.peerId),
        node.isConnected(connectedSupernodes),
    )

/**
 * "Connected · 24 ms · cluster of 3", the desktop supernode status line.
 *
 * Ping is included only after a sample with a measured round trip. A cluster
 * still says how many members it has; a single node keeps a short id.
 */
internal fun supernodeStatusLine(node: SupernodeInfo, state: AppState): String {
    val up = node.isConnected(state.connectedSupernodes)
    val parts = mutableListOf(if (up) "Connected" else "Offline")
    state.statsForSupernode(node)?.let { parts += it.pingLabel }
    parts += if (node.clusterSize > 1) {
        "cluster of ${node.clusterSize}"
    } else {
        node.peerId.take(16)
    }
    return parts.joinToString(" · ")
}

/** True when [id] is a supernode this profile already knows or is connected to. */
internal fun AppState.knowsSupernode(id: String): Boolean {
    val key = id.videoKey()
    if (key.isEmpty()) return false
    if (key in connectedSupernodes) return true
    if (roomNodes.any { node ->
            node.nodeId.videoKey() == key || node.members.any { it.videoKey() == key }
        }
    ) {
        return true
    }
    if (supernodeInfo.any { node ->
            node.identityPub.videoKey() == key ||
                node.peerId == id ||
                node.clusterMembers.any { it.videoKey() == key }
        }
    ) {
        return true
    }
    return supernodes.any { peer ->
        peer.isSupernode && (peer.identityPub.videoKey() == key || peer.peerId == id)
    }
}

/** True when [id] is a person in the peer list, under either spelling. */
internal fun AppState.knowsPeer(id: String): Boolean {
    val key = id.videoKey()
    if (key.isEmpty()) return false
    return peers.any { peer ->
        !peer.isSupernode && (
            peer.peerId == id ||
                peer.peerId.videoKey() == key ||
                (peer.identityPub.isNotEmpty() && peer.identityPub.videoKey() == key)
            )
    }
}

private fun Set<String>.containsPeer(id: String): Boolean {
    if (id.isEmpty()) return false
    val key = id.videoKey()
    return any { it == id || (key.isNotEmpty() && it.videoKey() == key) }
}

/** This peer's own measured sample. A non-positive round trip is not a ping. */
private fun AppState.peerSample(peerId: String): NodeConnectionStats? {
    val peer = peers.firstOrNull { it.peerId == peerId || it.peerId.videoKey() == peerId.videoKey() }
    val keys = listOfNotNull(
        peerId.videoKey().takeIf { it.isNotEmpty() },
        peer?.identityPub?.videoKey()?.takeIf { it.isNotEmpty() },
    )
    return keys.firstNotNullOfOrNull { key -> peerStats[key]?.takeIf { it.rttMs > 0 } }
}

/**
 * The supernode carrying relayed peers.
 *
 * A node whose QUIC relay is up (`stats.relay`) is the one actually
 * supporting relay. A node that is only on its WebSocket is used when no
 * relay session is up, and the path is still Relayed. Among the nodes that
 * qualify, the lowest measured ping wins. A disconnected node is not a
 * candidate, and a sample with no round trip is not shown as a ping.
 */
private data class SupportingNode(
    val name: String,
    val ids: Set<String>,
    val stats: NodeConnectionStats?,
    val relay: Boolean,
)

private fun AppState.supportingSupernode(): SupportingNode? {
    if (connectedSupernodes.isEmpty()) return null
    val found = mutableListOf<SupportingNode>()
    fun add(name: String, rawIds: Iterable<String>) {
        val ids = rawIds.map { it.videoKey() }.filter { it.isNotEmpty() }.toSet()
        if (ids.none { it in connectedSupernodes }) return
        if (found.any { candidate -> candidate.ids.any { it in ids } }) return
        val relay = ids.any { nodeStats[it]?.relay == true }
        found += SupportingNode(
            name = name.ifBlank { ids.first().take(12) },
            ids = ids,
            stats = statsAmong(ids, connected = true),
            relay = relay,
        )
    }
    for (node in roomNodes) {
        if (node.isConnected(connectedSupernodes)) add(node.label, node.members + node.nodeId)
    }
    for (node in supernodeInfo) {
        if (!node.isConnected(connectedSupernodes)) continue
        val name = node.displayName.ifBlank {
            node.peerId.take(12).ifBlank { node.identityPub.take(12) }
        }
        add(name, node.clusterMembers + listOf(node.identityPub, node.peerId))
    }
    for (peer in supernodes) {
        if (!peer.isSupernode) continue
        add(
            peer.displayName.ifBlank { peer.handle }.ifBlank { peer.peerId.take(12) },
            listOf(peer.identityPub, peer.peerId),
        )
    }
    for (id in connectedSupernodes) add(id.take(12), listOf(id))
    val carrying = found.filter { it.relay }.ifEmpty { found }
    if (carrying.isEmpty()) return null
    val measured = carrying.filter { (it.stats?.rttMs ?: 0.0) > 0.0 }
    return (measured.ifEmpty { carrying }).minBy { it.stats?.rttMs ?: Double.MAX_VALUE }
}

/**
 * Direct when [peerId] has a live QUIC session, Relayed when a supernode is
 * what is keeping them up, and null when they are offline.
 *
 * The relayed ping is the supporting supernode's, never a leftover direct
 * sample. Offline stays null even if a sample is still stored.
 */
internal fun AppState.peerLink(peerId: String): PeerLink? {
    if (peerId.isEmpty()) return null
    val direct = directPeers.containsPeer(peerId)
    if (!direct && !relayPresentPeers.containsPeer(peerId)) return null
    if (direct) return PeerLink(PeerRoute.DIRECT, peerSample(peerId))
    val via = supportingSupernode()
    return PeerLink(route = PeerRoute.RELAYED, stats = via?.stats, via = via?.name.orEmpty())
}

/**
 * [AppState.streamingPeers] minus anyone we no longer share a room or call with.
 *
 * Camera state is an edge — the sender announces it once per toggle and
 * replays it only when it sees an `SfuPeerJoined` — so what we were told has
 * to be kept for as long as we can still hear the matching "off". That is as
 * long as the sender is on a roster we hold, not as long as our voice is up:
 * leaving voice on Android keeps the SFU membership and the chat
 * subscription, and rejoining sends no join the sender could replay to.
 * Clearing on voice leave is what made a streaming member look idle after a
 * leave and rejoin. Someone who leaves mid-stream sends no "off", so their
 * departure from every roster is what retires the entry instead.
 */
internal fun AppState.streamingStillPresent(): Set<String> {
    val present = (roomVoiceRosters.values.asSequence() + roomTextRosters.values.asSequence())
        .flatten()
        .map { it.videoKey() }
        .toMutableSet()
    call?.peerId?.let { id ->
        present += id.videoKey()
        peers.firstOrNull { it.peerId == id }?.identityPub?.let { present += it.videoKey() }
    }
    return streamingPeers.filterTo(mutableSetOf()) { it in present }
}

/**
 * One file moving right now.
 *
 * [progress] is 0..1. [speedLabel] is empty until a quarter-second of
 * progress has been measured, then `1.2 MB/s`. The window and the 0.45
 * smoothing match `TransferSpeed` in the core.
 */
data class LiveTransfer(
    val progress: Float = 0f,
    val name: String = "",
    val speedLabel: String = "",
    val markedProgress: Float = -1f,
    val markedAtMs: Long = 0L,
    val bytesPerSec: Double = 0.0,
)

/** Offer facts the rate needs: original size, and a name for the progress line. */
data class TransferFacts(
    val sizeBytes: Long = 0L,
    val name: String = "",
)

/** Same 250 ms window as the desktop's `TransferSpeed`. */
internal const val TRANSFER_SPEED_WINDOW_MS = 250L

private const val TRANSFER_SPEED_SMOOTH = 0.45

/** `1.2 MB/s`, or empty below 1 B/s. Units match the desktop's `format_byte_size`. */
internal fun formatTransferSpeed(bytesPerSec: Double): String {
    if (!bytesPerSec.isFinite() || bytesPerSec < 1.0) return ""
    val body = when {
        bytesPerSec >= 1024.0 * 1024.0 * 1024.0 ->
            "%.1f GB".format(Locale.US, bytesPerSec / (1024.0 * 1024.0 * 1024.0))
        bytesPerSec >= 1024.0 * 1024.0 ->
            "%.1f MB".format(Locale.US, bytesPerSec / (1024.0 * 1024.0))
        bytesPerSec >= 1024.0 ->
            "%.1f KB".format(Locale.US, bytesPerSec / 1024.0)
        else -> "${bytesPerSec.toLong()} B"
    }
    return "$body/s"
}

/** File name from an offer path, for the progress line. */
internal fun transferFileName(path: String): String =
    path.substringAfterLast('/').substringAfterLast('\\')

/**
 * Fold one progress sample into [prev].
 *
 * The first sample only opens the window. A sample before
 * [TRANSFER_SPEED_WINDOW_MS] keeps the previous rate. A quiet window clears
 * it. A backwards sample (a chunk the transport did not take) restarts the
 * window and keeps the last rate.
 */
internal fun LiveTransfer.observe(
    progress: Float,
    sizeBytes: Long,
    nowMs: Long,
    name: String,
): LiveTransfer {
    val clamped = if (progress.isFinite()) progress.coerceIn(0f, 1f) else 0f
    val named = name.ifBlank { this.name }
    if (markedProgress < 0f) {
        return copy(
            progress = clamped,
            name = named,
            markedProgress = clamped,
            markedAtMs = nowMs,
        )
    }
    if (nowMs < markedAtMs || clamped < markedProgress) {
        return copy(
            progress = clamped,
            name = named,
            markedProgress = clamped,
            markedAtMs = nowMs,
        )
    }
    val dtMs = nowMs - markedAtMs
    if (dtMs < TRANSFER_SPEED_WINDOW_MS) {
        return copy(progress = clamped, name = named)
    }
    val dt = dtMs / 1000.0
    val gained = (clamped - markedProgress).toDouble() * sizeBytes.toDouble()
    val nextRate = if (sizeBytes <= 0L || gained <= 0.0 || dt <= 0.0) {
        0.0
    } else {
        val instant = gained / dt
        if (bytesPerSec <= 0.0) {
            instant
        } else {
            TRANSFER_SPEED_SMOOTH * instant + (1.0 - TRANSFER_SPEED_SMOOTH) * bytesPerSec
        }
    }
    return copy(
        progress = clamped,
        name = named,
        speedLabel = formatTransferSpeed(nextRate),
        markedProgress = clamped,
        markedAtMs = nowMs,
        bytesPerSec = nextRate,
    )
}

/** `42%` or `42% · 1.2 MB/s`. */
internal fun LiveTransfer.progressCaption(): String {
    val pct = (progress.coerceIn(0f, 1f) * 100f).roundToInt()
    return if (speedLabel.isEmpty()) "$pct%" else "$pct% · $speedLabel"
}

/** An inbound offer: nothing arrives until it is accepted. */
data class FileOffer(
    val transferId: String,
    val peerId: String,
    val name: String,
    val size: Long,
    /**
     * True for a room offer, which is an advertisement rather than a push.
     *
     * Accepting one asks the originator to start sending; accepting a 1:1
     * offer just lets bytes already on their way through. Different commands,
     * so the difference has to survive into the dialog.
     */
    val isRoom: Boolean = false,
)

/** A finished download sitting in app storage. */
data class SavedFile(val name: String, val path: String)

/** The device-local preferences, mirrored into state so the UI recomposes. */
data class Prefs(
    val frontCamera: Boolean = true,
    val voiceActivation: Boolean = true,
    val theme: String = AppSettings.THEME_SYSTEM,
    /** Portable skin JSON; empty for the built-in palette. */
    val skin: String = "",
    /** Text size adjustment in percent, −50…+200. 0 is the designed size. Not part of [skin]. */
    val fontScalePercent: Int = 0,
    /** Chat date and time layout. Same ids as the desktop. Not part of [skin]. */
    val timeFormat: String = DateTimeFormats.DEFAULT,
    /** How long a file this device shares can still be started, in seconds. */
    val fileOfferTtlSecs: Int = AppSettings.FILE_OFFER_TTL_DEFAULT_SECS,
    val inputGain: Int = 100,
    val outputGain: Int = 100,
    val noiseStrength: Int = 2,
    val voiceBitrate: Int = 32_000,
    /** Opus decoder complexity, 0–10. 5 is Deep PLC. */
    val decoderComplexity: Int = AppSettings.DECODER_COMPLEXITY_DEFAULT,
    /** Rooms list order. Same choices as the desktop. */
    val roomListOrder: RoomListOrder = RoomListOrder(),
    /** Room ids whose text messages alert. Empty mutes every room. */
    val roomMessageAlerts: Set<String> = emptySet(),
)


class AppViewModel(app: Application) : AndroidViewModel(app) {

    private val core = DoubleSlashCore.get(app)

    /** Optional Keystore-backed "stay unlocked" storage. Empty until opted in. */
    private val vault = IdentityVault(app)

    /** Device-local preferences; the display name lives on the peer record. */
    private val settings = AppSettings(app)
    private val audioRouter = AudioRouter(app)

    /** Recent room-message ids, so a cluster fan-out does not alert once per node. */
    private val seenRoomMessages = ArrayDeque<String>()

    /** A room-alert notification tapped before the room list was loaded. */
    private var pendingAlertRoomId: String? = null

    /**
     * The room an accepted room link named, with the node that hosts it,
     * until `room.list` lists it and it can be opened.
     */
    private var pendingInviteRoom: Pair<String, String>? = null

    /** The supernode that delivered [pendingAlertRoomId], when the tap named one. */
    private var pendingAlertSupernodeId: String = ""

    private val _state = MutableStateFlow(AppState())
    val state: StateFlow<AppState> = _state.asStateFlow()

    /**
     * An invite link received while the core was still locked.
     *
     * Tapping a `doubleslash://` link is a normal way to open the app for the
     * first time, so the link routinely arrives before there is anything to
     * hand it to. Held here and replayed once unlock succeeds.
     */
    private var pendingInvite: String? = null

    val coreVersion: String get() = core.version()

    init {
        viewModelScope.launch {
            core.events.collect(::onCoreEvent)
        }
        viewModelScope.launch {
            core.stopped.collect {
                // A reconnect can land between emit and collect; don't wipe a
                // session that is already running again.
                if (!core.isRunning) resetUiToLocked()
            }
        }
        viewModelScope.launch {
            IncomingCallNotifier.cleared.collect { peerId ->
                _state.update { s ->
                    if (s.call?.peerId == peerId && s.call.phase == CallPhase.INCOMING) {
                        s.copy(call = null)
                    } else {
                        s
                    }
                }
            }
        }
        _state.update { it.copy(prefs = prefsSnapshot()) }
        attemptAutoUnlock()
    }

    // ── Settings ──────────────────────────────────────────────────────────

    fun openSettings(section: SettingsSection = SettingsSection.IDENTITY) {
        _state.update { it.copy(screen = Screen.Settings(section)) }
        refreshSupernodes()
    }

    fun closeSettings() = _state.update { it.copy(screen = Screen.Home) }

    /** Open a supernode's portal. */
    fun openPortal(node: SupernodeInfo) = _state.update {
        it.copy(screen = Screen.Portal(node.peerId, node.displayName))
    }

    /** Open a supernode's portal from its row in the Rooms list. */
    fun openPortal(node: RoomNodeInfo) = _state.update {
        it.copy(screen = Screen.Portal(node.peerId.ifBlank { node.nodeId }, node.label, back = Screen.Home))
    }

    /**
     * Leave the portal, closing any game channel it opened.
     *
     * The page cannot be relied on to close it: a WebView torn down mid-frame
     * never runs its unload handler, and the supernode would keep the lobby
     * slot until it timed out.
     */
    fun closePortal() {
        val portal = _state.value.screen as? Screen.Portal
        _state.update { it.copy(screen = portal?.back ?: Screen.Settings()) }
        portal?.let { open ->
            viewModelScope.launch {
                core.command("portal.close") { put("supernode_id", open.supernodeId) }
            }
        }
    }

    /** The core handle the portal bridge issues its commands through. */
    fun portalCore(): DoubleSlashCore = core

    /**
     * Set the name peers see, and tell them.
     *
     * Peers cache the handle, so a rename that is not announced leaves
     * everyone else showing the old one — the core broadcasts for us.
     */
    fun setHandle(handle: String) = viewModelScope.launch {
        val reply = core.command("identity.set_handle") { put("handle", handle.trim()) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        refreshIdentity()
        _state.update { it.copy(notice = "Name updated.") }
    }

    fun setFrontCamera(front: Boolean) {
        settings.frontCamera = front
        _state.update { it.copy(prefs = it.prefs.copy(frontCamera = front)) }
    }

    fun setVoiceActivation(enabled: Boolean) {
        settings.voiceActivation = enabled
        _state.update { it.copy(prefs = it.prefs.copy(voiceActivation = enabled)) }
    }

    /**
     * Push the stored audio tuning at the core.
     *
     * Called on every change and again when a call starts: the call controller
     * does not persist anything, so a setting made between calls would
     * otherwise be forgotten by the next one.
     */
    fun applyAudioTuning() = viewModelScope.launch {
        core.command("audio.tune") {
            put("input_gain", settings.inputGain)
            put("output_gain", settings.outputGain)
            put("noise_strength", settings.noiseStrength)
            put("noise_suppression", settings.noiseStrength > 0)
            put("bitrate_bps", settings.voiceBitrate)
            put("voice_activation", settings.voiceActivation)
            put("decoder_complexity", settings.decoderComplexity)
        }
    }

    fun setInputGain(value: Int) {
        settings.inputGain = value
        _state.update { it.copy(prefs = it.prefs.copy(inputGain = settings.inputGain)) }
        applyAudioTuning()
    }

    fun setOutputGain(value: Int) {
        settings.outputGain = value
        _state.update { it.copy(prefs = it.prefs.copy(outputGain = settings.outputGain)) }
        applyAudioTuning()
    }

    fun setNoiseStrength(value: Int) {
        settings.noiseStrength = value
        _state.update { it.copy(prefs = it.prefs.copy(noiseStrength = settings.noiseStrength)) }
        applyAudioTuning()
    }

    fun setVoiceBitrate(value: Int) {
        settings.voiceBitrate = value
        _state.update { it.copy(prefs = it.prefs.copy(voiceBitrate = settings.voiceBitrate)) }
        applyAudioTuning()
    }

    fun setDecoderComplexity(value: Int) {
        settings.decoderComplexity = value
        _state.update {
            it.copy(prefs = it.prefs.copy(decoderComplexity = settings.decoderComplexity))
        }
        applyAudioTuning()
    }

    // ── Supernodes ───────────────────────────────────────────────

    fun refreshSupernodes() = viewModelScope.launch {
        val reply = core.command("supernode.list")
        if (!reply.ok) return@launch
        val nodes = reply.decodeList<SupernodeInfo>(core, "supernodes")
        _state.update { it.copy(supernodeInfo = nodes) }
        applyConnected(reply.stringList("connected"))
        // Settings draws each node's avatar.
        refreshAvatars(nodes.map { it.peerId })
    }

    /**
     * Read from the core which supernodes are up.
     *
     * A screen that attaches to a session already running (the app reopened
     * after Back, say) missed the connect events, so it showed "Offline" and no
     * call icons over a working connection.
     */
    private fun syncConnection() = viewModelScope.launch {
        val reply = core.command("supernode.list")
        if (reply.ok) applyConnected(reply.stringList("connected"))
    }

    private fun applyConnected(ids: List<String>) {
        val connected = ids.map { it.trimEnd('=') }.toSet()
        _state.update {
            it.copy(
                connectedSupernodes = connected,
                connectionMode = if (connected.isEmpty()) {
                    it.connectionMode
                } else {
                    maxOf(it.connectionMode, ConnectionMode.RELAY)
                },
                // A node that dropped out must not keep showing its last ping.
                // The sample is keyed by the same session id this set holds.
                nodeStats = it.nodeStats.filterKeys { key -> key in connected },
            )
        }
    }

    /**
     * Forget a supernode.
     *
     * Rooms hosted there stay in the store, so re-adding it later finds them
     * again — the same choice the desktop makes.
     */
    fun removeSupernode(nodeId: String) = viewModelScope.launch {
        val reply = core.command("supernode.remove") { put("node_id", nodeId) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update { it.copy(notice = "Supernode removed.") }
        refreshSupernodes()
        refreshPeers()
    }

    fun setTheme(theme: String) {
        settings.theme = theme
        _state.update { it.copy(prefs = it.prefs.copy(theme = theme)) }
    }

    /** Text size adjustment in percent. Clamped by [AppSettings] to −50…+200. */
    fun setFontScalePercent(percent: Int) {
        settings.fontScalePercent = percent
        _state.update { it.copy(prefs = it.prefs.copy(fontScalePercent = settings.fontScalePercent)) }
    }

    /** Chat date and time layout. Unknown ids are stored as the 12-hour default. */
    fun setTimeFormat(id: String) {
        settings.timeFormat = id
        _state.update { it.copy(prefs = it.prefs.copy(timeFormat = settings.timeFormat)) }
    }

    /** How long a file this device shares can still be started. Other numbers become one hour. */
    fun setFileOfferTtlSecs(secs: Int) {
        settings.fileOfferTtlSecs = secs
        _state.update { it.copy(prefs = it.prefs.copy(fileOfferTtlSecs = settings.fileOfferTtlSecs)) }
    }

    /** Apply and keep a skin (portable JSON, or "" for the built-in palette). */
    fun setSkin(skin: String) {
        settings.skin = skin
        _state.update { it.copy(prefs = it.prefs.copy(skin = skin)) }
    }

    /** Name, people count, or manual. The first manual choice freezes the list as it stands. */
    fun setRoomSortMode(mode: String) {
        val current = _state.value
        val visible = current.rooms.filter { current.showHiddenRooms || !it.hidden }
        storeRoomOrder(
            roomOrderWithMode(
                current.prefs.roomListOrder,
                mode,
                visible,
                current.roomVoiceRosters,
                current.roomTextRosters,
            ),
        )
    }

    /** Keep [room] first among its siblings, or stop doing that. */
    fun toggleRoomPin(room: Room) {
        storeRoomOrder(withRoomPinToggled(_state.value.prefs.roomListOrder, room.listOrderKey()))
    }

    /** Move a supernode row one place. [delta] is -1 or 1. */
    fun moveNode(nodeId: String, delta: Int) {
        val current = _state.value
        val visible = current.rooms.filter { current.showHiddenRooms || !it.hidden }
        val nodes = groupRoomsByNode(visible, current.roomNodes, current.prefs.roomListOrder)
            .map { it.node }
        storeRoomOrder(moveNodeInOrder(current.prefs.roomListOrder, nodes, nodeId, delta))
    }

    /** Move [room] one place among its siblings. [delta] is -1 or 1. */
    fun moveRoom(room: Room, delta: Int) {
        val current = _state.value
        val visible = current.rooms.filter { current.showHiddenRooms || !it.hidden }
        storeRoomOrder(
            moveRoomInOrder(
                current.prefs.roomListOrder,
                visible,
                room,
                delta,
                current.roomVoiceRosters,
                current.roomTextRosters,
            ),
        )
    }

    /**
     * Name a supernode on this phone only. Blank goes back to the operator's
     * title. Kept in the peer store, so it travels in backups.
     */
    fun renameSupernode(nodeId: String, name: String) = viewModelScope.launch {
        val reply = core.command("supernode.rename") {
            put("node_id", nodeId)
            put("name", name.trim())
        }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        refreshRooms()
        refreshSupernodes()
    }

    /** Fold a supernode's rooms under its row, or unfold them. Saved with the order. */
    fun setNodeCollapsed(nodeId: String, collapsed: Boolean) {
        val order = _state.value.prefs.roomListOrder
        if (nodeId.isBlank() || order.isNodeCollapsed(nodeId) == collapsed) return
        storeRoomOrder(withNodeCollapsed(order, nodeId, collapsed))
    }

    private fun storeRoomOrder(order: RoomListOrder) {
        settings.roomListOrderJson = order.toJson()
        _state.update { it.copy(prefs = it.prefs.copy(roomListOrder = order)) }
    }

    /**
     * Open the identity with a stored key, when the user has asked for that.
     *
     * A stale key is not an error worth showing: the identity may have been
     * replaced, or the Keystore entry dropped. Either way the stored key is
     * forgotten and the passphrase screen appears as though it had never been
     * set - which is also what happens on a device where nothing is stored.
     */
    private fun attemptAutoUnlock() {
        val stored = vault.load() ?: return
        _state.update { it.copy(autoUnlocking = true, busy = true) }

        viewModelScope.launch {
            val result = core.start(passphrase = "", storedKey = stored)
            if (result.isFailure) {
                vault.clear()
                _state.update {
                    it.copy(autoUnlocking = false, busy = false, stayUnlocked = false)
                }
                return@launch
            }
            _state.update { it.copy(autoUnlocking = false, stayUnlocked = true) }
            onCoreStarted()
        }
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────

    /**
     * Unlock with a typed passphrase.
     *
     * [stayUnlocked] is the user's explicit choice on the unlock screen. False
     * also *clears* a key stored earlier, so unticking the box is a way to turn
     * the feature off rather than only declining to renew it.
     */
    fun unlock(
        passphrase: String,
        stayUnlocked: Boolean = false,
        keyfile: android.net.Uri? = null,
    ) {
        if (_state.value.busy) return
        _state.update { it.copy(busy = true, error = null) }

        viewModelScope.launch {
            // The core reads the keyfile itself, repeatedly, so it needs a
            // sandbox path rather than the picker's uri - same constraint as
            // sending a file.
            val stagedKeyfile = keyfile?.let { uri ->
                withContext(Dispatchers.IO) { FileStaging.stageForSend(getApplication(), uri) }
            }
            if (keyfile != null && stagedKeyfile == null) {
                _state.update { it.copy(busy = false, error = "Could not read that keyfile.") }
                return@launch
            }

            val result = core.start(passphrase, stagedKeyfile?.path.orEmpty())
            result.onFailure { e ->
                // The overwhelmingly common cause is a wrong passphrase, and
                // the Rust error text says so; surface it rather than a
                // generic "could not start".
                _state.update {
                    it.copy(busy = false, error = e.message ?: "could not start the core")
                }
                return@launch
            }

            val remembered = if (stayUnlocked) rememberIdentityKey() else {
                vault.clear()
                false
            }
            _state.update { it.copy(stayUnlocked = remembered) }
            onCoreStarted()
        }
    }

    /**
     * Ask the core for the identity file key and seal it in the Keystore.
     *
     * Returns whether it will actually survive the next launch, so the UI can
     * say "you will still be asked" instead of quietly promising otherwise.
     */
    private suspend fun rememberIdentityKey(): Boolean {
        val reply = core.command("identity.export_key")
        val key = reply.stringOrEmpty("key")
        if (!reply.ok || key.isBlank()) {
            _state.update { it.copy(notice = "Could not stay unlocked — you will be asked again next time.") }
            return false
        }
        if (!vault.store(key)) {
            _state.update { it.copy(notice = "This device would not store the key — you will be asked again next time.") }
            return false
        }
        return true
    }

    /** Shared tail of both unlock paths. */
    private suspend fun onCoreStarted() {
        CoreService.start(getApplication())
        applyAudioTuning()
        val next = if (settings.acceptedTermsVersion >= Legal.TERMS_VERSION) {
            Screen.Home
        } else {
            Screen.Terms
        }
        _state.update { it.copy(busy = false, screen = next) }
        refreshIdentity()
        refreshPeers()
        refreshRooms()
        // The session may have been connected before this screen attached.
        syncConnection()

        // Invites wait until terms are accepted so a first-run tap cannot
        // land in a room before the policy gate.
        if (next == Screen.Home) {
            pendingInvite?.let { url ->
                pendingInvite = null
                acceptInvite(url)
            }
        }
    }

    fun acceptTerms() {
        settings.acceptedTermsVersion = Legal.TERMS_VERSION
        _state.update { it.copy(screen = Screen.Home) }
        pendingInvite?.let { url ->
            pendingInvite = null
            acceptInvite(url)
        }
    }

    fun declineTerms() = lock()

    fun lock() {
        CoreService.stop(getApplication())
        core.stop()
        resetUiToLocked()
    }

    /** Device-local prefs as they stand now, not the defaults on a fresh [AppState]. */
    private fun prefsSnapshot(): Prefs = Prefs(
        frontCamera = settings.frontCamera,
        voiceActivation = settings.voiceActivation,
        theme = settings.theme,
        skin = settings.skin,
        fontScalePercent = settings.fontScalePercent,
        timeFormat = settings.timeFormat,
        fileOfferTtlSecs = settings.fileOfferTtlSecs,
        inputGain = settings.inputGain,
        outputGain = settings.outputGain,
        noiseStrength = settings.noiseStrength,
        voiceBitrate = settings.voiceBitrate,
        decoderComplexity = settings.decoderComplexity,
        roomListOrder = parseRoomListOrder(settings.roomListOrderJson),
        roomMessageAlerts = settings.roomMessageAlerts,
    )

    /**
     * Return to the unlock screen after the core has stopped.
     *
     * Called from [lock] and from the notification Disconnect / FGS-timeout
     * path, which stop the core without going through the ViewModel. Theme
     * and audio prefs live in [AppSettings], so they have to be copied back
     * onto a fresh [AppState] or a disconnect would also reset the theme.
     * A voice join still waiting on admission is dropped too: the roster that
     * arrives after the next unlock must not open the microphone.
     */
    private fun resetUiToLocked() {
        pendingVoiceJoin = null
        pendingInviteRoom = null
        IncomingCallNotifier.cancel(getApplication())
        RoomMessageNotifier.cancelAll(getApplication())
        CameraCapture.stop()
        _state.value = AppState(prefs = prefsSnapshot())
    }

    /**
     * Lock and forget the stored key, so the next launch asks again.
     *
     * The thing to reach for when handing the phone to someone else. Mirrors
     * the desktop's "Lock Identity & Quit". Forgetting the key is part of
     * locking on purpose: a lock that a relaunch undoes is not a lock.
     */
    fun lockAndForget() {
        vault.clear()
        lock()
    }

    /**
     * Turn staying unlocked on or off while the core is already running.
     *
     * Turning it on works at any time because the core can re-export the file
     * key on demand - the user does not have to lock and retype a passphrase
     * just to change their mind.
     */
    fun setStayUnlocked(enabled: Boolean) {
        if (!enabled) {
            vault.clear()
            _state.update { it.copy(stayUnlocked = false, notice = "Stored key forgotten.") }
            return
        }

        viewModelScope.launch {
            val remembered = rememberIdentityKey()
            _state.update {
                if (remembered) {
                    it.copy(stayUnlocked = true, notice = "This device will stay unlocked.")
                } else {
                    it.copy(stayUnlocked = false)
                }
            }
        }
    }

    // ── Reads ─────────────────────────────────────────────────────────────

    /** Our own peer id, once the core has reported it. */
    private fun identityPeerId(): String = _state.value.identity.peerId

    private suspend fun refreshIdentity() {
        val reply = core.command("identity.info")
        if (!reply.ok) return
        _state.update {
            it.copy(
                identity = IdentityInfo(
                    publicId = reply.stringOrEmpty("public_id"),
                    peerId = reply.stringOrEmpty("peer_id"),
                    fingerprint = reply.stringOrEmpty("fingerprint"),
                    handle = reply.stringOrEmpty("handle"),
                ),
            )
        }
    }

    // A pre-block snapshot must not finish after the block-result refresh.
    private val peerRefresh = Mutex()

    fun refreshPeers() = viewModelScope.launch {
        peerRefresh.withLock {
            val identity = _state.value.identity.publicId
            val reply = core.command("peer.list")
            if (_state.value.identity.publicId != identity) return@withLock
            if (!reply.ok) {
                _state.update { it.copy(error = reply.errorText) }
                return@withLock
            }
            // Supernodes are infrastructure, not people — the desktop client
            // keeps them out of the contact list too.
            val all = reply.decodeList<Peer>(core, "peers")
            _state.update {
                it.copy(
                    // Our own identity is the pinned row above the list instead.
                    peers = all.filterNot { p -> p.isSupernode || p.isOwnIdentity(it.identity) },
                    blockedPeople = reply.decodeList<BlockedPerson>(core, "blocked_people"),
                    // Creating a room needs the full list of available hosts.
                    supernodes = all.filter { p -> p.isSupernode },
                )
            }
            refreshAvatars(all.filterNot { it.isSupernode }.map { it.peerId } + identityPeerId())
        }
    }

    /**
     * Forget a peer: drop the record and any call in progress with them.
     *
     * Local only, and not a revocation - they keep whatever they already have,
     * and an old invite of theirs would let them back in. It is the same
     * operation as the desktop's "Remove Peer".
     */
    fun removePeer(peerId: String) = viewModelScope.launch {
        val reply = core.command("peer.remove") { put("peer_id", peerId) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update { it.copy(notice = "Peer removed.") }
        refreshPeers()
    }

    /**
     * Delete one message from local history.
     *
     * Local only - the peer keeps their copy. The desktop behaves the same
     * way; there is no "delete for everyone" in the protocol.
     */
    fun deleteMessage(messageId: String) = viewModelScope.launch {
        val reply = core.command("chat.delete") { put("message_id", messageId) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update { it.copy(messages = it.messages.filterNot { m -> m.id == messageId }) }
    }

    /** Re-send a failed message, keeping its id so the peer can deduplicate. */
    fun retryMessage(messageId: String) = viewModelScope.launch {
        val reply = core.command("chat.retry") { put("message_id", messageId) }
        if (!reply.ok) {
            _state.update {
                it.copy(error = reply.errorText ?: "still could not send")
            }
        }
        (_state.value.screen as? Screen.Chat)?.let { loadHistory(it.peer.peerId) }
    }

    // ── History ─────────────────────────────────────────────────────

    // Serialize reads with per-peer clears so an older in-flight history page
    // cannot put deleted messages back on screen.
    private val historyAccess = Mutex()

    fun clearPeerHistory(peerId: String) = viewModelScope.launch {
        historyAccess.withLock {
            val identity = _state.value.identity.publicId
            val reply = core.command("chat.clear") { put("peer_id", peerId) }
            if (_state.value.identity.publicId != identity) return@withLock
            if (!reply.ok) {
                _state.update { it.copy(error = reply.errorText) }
                return@withLock
            }
            _state.update {
                it.copy(
                    messages = if ((it.screen as? Screen.Chat)?.peer?.peerId == peerId) emptyList() else it.messages,
                    notice = "Chat history cleared on this device.",
                )
            }
        }
    }

    private fun purgeBlockedMessages(publicId: String) = viewModelScope.launch {
        historyAccess.withLock {
            val identity = _state.value.identity.publicId
            val reply = core.command("chat.purge_blocked") { put("peer_id", publicId) }
            if (_state.value.identity.publicId != identity) return@withLock
            if (!reply.ok) {
                _state.update { it.copy(error = "Person remains blocked; ${reply.errorText}", notice = null) }
                return@withLock
            }
            val aliases = reply.decodeList<String>(core, "identity_aliases").map { it.trimEnd('=') }.toSet()
            val roomCounts = (reply["room_unread"] as? JsonObject)?.mapValues { (_, value) ->
                value.jsonPrimitive.content.toIntOrNull() ?: 0
            }.orEmpty()
            _state.update { state ->
                val peer = (state.screen as? Screen.Chat)?.peer
                val clearDirect = peer != null && (peer.peerId.trimEnd('=') in aliases || peer.identityPub.trimEnd('=') in aliases)
                var unread = state.roomUnread
                for ((roomId, count) in roomCounts) unread = if (count > 0) unread + (roomId to count) else unread - roomId
                state.copy(
                    messages = if (clearDirect) emptyList() else state.messages,
                    roomMessages = state.roomMessages.filterNot { it.senderId.trimEnd('=') in aliases },
                    roomUnread = unread,
                    notice = "Blocked; purged ${reply.number("removed").toInt()} messages from this device.",
                    error = reply.string("refresh_error")?.takeIf { it.isNotBlank() },
                )
            }
            roomCounts.keys.forEach { RoomMessageNotifier.cancel(getApplication(), it) }
        }
    }

    /**
     * Delete every message on this device.
     *
     * Local only: peers keep their copies, and the protocol has no delete for
     * everyone. Worth saying plainly in the UI, because "delete all messages"
     * reads like it reaches further than it does.
     */
    fun purgeChatHistory() = viewModelScope.launch {
        val reply = core.command("chat.purge_all")
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update {
            it.copy(
                messages = emptyList(),
                notice = "Deleted ${reply.number("removed").toInt()} messages.",
            )
        }
    }

    /** Drop messages older than [days], keeping the rest. */
    fun trimChatHistory(days: Int) = viewModelScope.launch {
        val reply = core.command("chat.trim") { put("days", days) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update {
            it.copy(notice = "Removed ${reply.number("removed").toInt()} older messages.")
        }
    }

    // ── Avatar ─────────────────────────────────────────────────────

    /** Render an avatar for a config that has not been saved yet. */
    suspend fun previewAvatar(configJson: String): AvatarArt? {
        val reply = core.command("avatar.svg") {
            put("peer_id", _state.value.identity.peerId)
            put("config", configJson)
        }
        return if (reply.ok) parseAvatarSvg(reply.stringOrEmpty("svg")) else null
    }

    /**
     * Save our avatar config and tell peers.
     *
     * Peers cache the config, so an unannounced change leaves them rendering
     * the old avatar - the core broadcasts for us.
     */
    fun setAvatarConfig(configJson: String) = viewModelScope.launch {
        val reply = core.command("avatar.set_config") { put("config", configJson) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        // Drop the cached art for ourselves so the next read re-renders it.
        _state.update {
            it.copy(avatars = it.avatars - it.identity.peerId, notice = "Avatar updated.")
        }
        refreshAvatars(listOf(_state.value.identity.peerId))
    }

    // ── Files ─────────────────────────────────────────────────────────────

    /**
     * Offer a file to the peer whose chat is open.
     *
     * Staging copies the picked document into the sandbox first — see
     * [FileStaging] for why a `content://` uri cannot be handed to the core.
     */
    fun sendFile(uri: android.net.Uri) {
        val peer = (_state.value.screen as? Screen.Chat)?.peer ?: return

        viewModelScope.launch {
            val staged = withContext(Dispatchers.IO) {
                FileStaging.stageForSend(getApplication(), uri)
            }
            if (staged == null) {
                _state.update { it.copy(error = "Could not read that file.") }
                return@launch
            }

            val reply = core.command("file.send") {
                put("peer_id", peer.peerId)
                put("path", staged.path)
                put("rel_path", staged.displayName)
                put("offer_ttl_secs", settings.fileOfferTtlSecs)
            }
            // A send the core could not queue is still recorded, as failed,
            // so reload either way and show the bubble in its true state.
            loadHistory(peer.peerId)
            if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
        }
    }

    /**
     * Advertise a file to the room that is open.
     *
     * Nothing is sent yet: room files are advertised and pulled, so members
     * decide individually whether to spend the bandwidth.
     */
    fun sendRoomFile(uri: android.net.Uri) {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return

        viewModelScope.launch {
            val staged = withContext(Dispatchers.IO) {
                FileStaging.stageForSend(getApplication(), uri)
            }
            if (staged == null) {
                _state.update { it.copy(error = "Could not read that file.") }
                return@launch
            }

            val reply = core.command("file.send_room") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
                put("path", staged.path)
                put("rel_path", staged.displayName)
                put("offer_ttl_secs", settings.fileOfferTtlSecs)
            }
            // Same contract as sendRoomChat: the core records our own offer in
            // the room history, and the supernode never echoes it back to us,
            // so reloading is what puts the bubble on screen.
            loadRoomHistory(room)
            if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
        }
    }

    /** Build a shareable link for the open room. */
    fun generateRoomInvite() {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return
        copyRoomInvite(room)
    }

    /**
     * Copy a shareable link for [room].
     *
     * The link is on the clipboard and shown, the same pair the desktop's
     * "Copy Room Invite" does: copied, then the link left on screen.
     */
    fun copyRoomInvite(room: Room) = mintRoomInvite(room, peerId = null)

    /**
     * Copy a link for [room] bound to [peer].
     *
     * The core attaches an owner-signed SpaceGrant for that contact, so a
     * private room admits them after the supernode restarts.
     */
    fun copyRoomInviteFor(room: Room, peer: Peer) = mintRoomInvite(room, peer.peerId)

    fun resetRoomInvites(room: Room) = viewModelScope.launch {
        val reply = core.command("room.reset_invites") {
            put("supernode_id", room.supernodeId)
            put("room_id", room.roomId)
        }
        refreshRooms()
        _state.update {
            if (reply.ok) it.copy(notice = "Room invites reset. Copy a new invite to let people back in.")
            else it.copy(error = reply.errorText)
        }
    }

    private fun mintRoomInvite(room: Room, peerId: String?) {
        viewModelScope.launch {
            val reply = core.command("room.invite") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
                if (!peerId.isNullOrBlank()) put("peer_id", peerId)
            }
            if (!reply.ok) {
                _state.update { it.copy(error = reply.errorText) }
                return@launch
            }
            val url = reply.stringOrEmpty("invite_url")
            if (url.isEmpty()) {
                _state.update {
                    it.copy(
                        error = if (peerId.isNullOrBlank()) {
                            "Couldn't build the invite — connect to the room's supernode first."
                        } else {
                            "Couldn't build the invite — you must own this room's Space and be connected to its supernode."
                        },
                    )
                }
                return@launch
            }
            copyPlain("Room invite", url)
            showInvite(url)
        }
    }

    private fun copyPlain(label: String, text: String) {
        val clipboard = getApplication<Application>()
            .getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        clipboard?.setPrimaryClip(ClipData.newPlainText(label, text))
    }

    /**
     * Continue a transfer that stopped after repeated resumes.
     *
     * The core already holds the bytes that arrived. This asks for the rest.
     */
    fun retryFile(transferId: String) = viewModelScope.launch {
        val reply = core.command("file.retry") { put("transfer_id", transferId) }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
        _state.update {
            it.copy(
                fileRetries = it.fileRetries - transferId,
                transfers = it.transfers + (transferId to (it.transfers[transferId] ?: LiveTransfer())),
            )
        }
    }

    /** Accept the pending offer, which is what actually starts the download. */
    fun acceptFileOffer() = respondToOffer(accept = true)

    /** Decline the pending offer. Nothing is sent; the sender simply waits. */
    fun rejectFileOffer() = respondToOffer(accept = false)

    private fun respondToOffer(accept: Boolean) {
        val offer = _state.value.fileOffer ?: return
        _state.update { it.copy(fileOffer = null) }

        val command = when {
            offer.isRoom && accept -> "file.accept_room"
            offer.isRoom -> "file.decline_room"
            accept -> "file.accept"
            else -> "file.reject"
        }

        viewModelScope.launch {
            val reply = core.command(command) { put("transfer_id", offer.transferId) }
            if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
        }
    }

    /** Copy the last completed download to wherever the user picked. */
    fun exportSavedFile(destination: android.net.Uri) {
        val saved = _state.value.savedFile ?: return
        viewModelScope.launch {
            val ok = withContext(Dispatchers.IO) {
                FileStaging.exportTo(getApplication(), saved.path, destination)
            }
            _state.update {
                if (ok) {
                    it.copy(notice = "Saved ${saved.name}.", savedFile = null)
                } else {
                    it.copy(error = "Could not save ${saved.name}.")
                }
            }
        }
    }

    fun dismissSavedFile() = _state.update { it.copy(savedFile = null) }

    /** Block or unblock a peer, mirroring the desktop's context menu. */
    fun setPeerBlocked(peerId: String, blocked: Boolean, label: String = "", purgeMessages: Boolean = false) = viewModelScope.launch {
        val reply = core.command(if (blocked) "peer.block" else "peer.unblock") {
            put("peer_id", peerId)
            put("label", label)
            put("purge_messages", blocked && purgeMessages)
        }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }
    }

    /**
     * Ask a supernode to host a new room.
     *
     * Nothing is stored locally here. The room is persisted when the supernode
     * answers with `RoomCreated`, which also adopts it into the Space tree —
     * so a create that never lands leaves no phantom room in the list.
     */
    fun createRoom(
        supernodeId: String,
        name: String,
        isPrivate: Boolean,
        parentRoomId: String = "",
    ) = viewModelScope.launch {
            val trimmed = name.trim()
            if (trimmed.isEmpty()) return@launch

            val reply = core.command("room.create") {
                put("supernode_id", supernodeId)
                put("room_name", trimmed)
                put("room_type", if (isPrivate) "private" else "public")
                if (parentRoomId.isNotBlank()) put("parent_room_id", parentRoomId)
            }
            if (!reply.ok) {
                _state.update { it.copy(error = reply.errorText) }
                return@launch
            }
            _state.update { it.copy(notice = "Creating \"$trimmed\"...") }
        }

    /**
     * Fetch identicons for peers we do not have one for yet.
     *
     * An avatar is a pure function of the peer's identity and their advertised
     * config, so it is fetched once and kept. Missing ones are fetched rather
     * than the whole set re-requested, because the common case after a refresh
     * is that nothing changed.
     */
    private fun refreshAvatars(ids: List<String>) = viewModelScope.launch {
        val have = _state.value.avatars
        val wanted = ids.filter { it.isNotBlank() && it !in have }
        if (wanted.isEmpty()) return@launch

        val fetched = mutableMapOf<String, AvatarArt>()
        wanted.forEach { id ->
            val reply = core.command("avatar.svg") { put("peer_id", id) }
            if (!reply.ok) return@forEach
            parseAvatarSvg(reply.stringOrEmpty("svg"))?.let { fetched[id] = it }
        }
        if (fetched.isNotEmpty()) {
            _state.update { it.copy(avatars = it.avatars + fetched) }
        }
    }

    fun refreshRooms() = viewModelScope.launch {
        val reply = core.command("room.list")
        if (!reply.ok) return@launch
        val nodes = reply.decodeList<RoomNodeInfo>(core, "nodes")
        val rooms = reply.decodeList<Room>(core, "rooms")
        _state.update { state ->
            val screen = when (val open = state.screen) {
                is Screen.RoomChat -> {
                    val fresh = resolveOpenRoom(open.room, rooms)
                    if (fresh != open.room) Screen.RoomChat(fresh) else open
                }
                else -> state.screen
            }
            state.copy(rooms = rooms, roomNodes = nodes, screen = screen)
        }
        // Each node row draws its avatar.
        refreshAvatars(nodes.map { it.peerId.ifBlank { it.nodeId } })
        openPendingAlertRoom()
        openPendingInviteRoom()
    }

    /**
     * Enter the room an accepted room link named, once it is listed.
     *
     * Opening a room subscribes to its text and does not join its voice, as
     * accepting a room invite should. A link opened while the app is running
     * used to save the room and leave the Peers screen in front.
     */
    private fun openPendingInviteRoom() {
        val (roomId, node) = pendingInviteRoom ?: return
        val screen = _state.value.screen
        if (screen is Screen.Unlock || screen is Screen.Terms) return
        val room = roomForAlert(_state.value.rooms, roomId, node) ?: return
        pendingInviteRoom = null
        selectTab(HomeTab.ROOMS)
        if ((screen as? Screen.RoomChat)?.room?.key != room.key) openRoom(room)
    }

    // ── Chat ──────────────────────────────────────────────────────────────

    fun openSelfChat() {
        val identity = _state.value.identity
        if (identity.peerId.isEmpty()) return
        openChat(Peer(peerId = identity.peerId, identityPub = identity.publicId,
            displayName = "Message myself"))
    }

    fun openChat(peer: Peer) {
        _state.update { it.copy(screen = Screen.Chat(peer), messages = emptyList()) }
        viewModelScope.launch {
            loadHistory(peer.peerId)
            core.command("chat.mark_read") { put("peer_id", peer.peerId) }
        }
    }

    /**
     * Open the 1:1 chat with a trusted room member.
     *
     * Leaves the room view the way the back button does — voice, if live,
     * carries on in the rail — so the chat is not stacked on a room screen
     * that no longer has its state.
     */
    fun messageRoomMember(peer: Peer) {
        if (_state.value.screen is Screen.RoomChat) closeRoom()
        openChat(peer)
    }

    fun closeChat() {
        _state.update { it.copy(screen = Screen.Home, messages = emptyList()) }
    }

    private suspend fun loadHistory(peerId: String) {
        historyAccess.withLock {
            val identity = _state.value.identity.publicId
            val reply = core.command("chat.history") { put("peer_id", peerId) }
            if (!reply.ok || _state.value.identity.publicId != identity) return@withLock
            _state.update {
                if ((it.screen as? Screen.Chat)?.peer?.peerId == peerId) {
                    it.copy(messages = reply.decodeList<ChatMessage>(core, "messages"))
                } else it
            }
        }
    }

    fun sendChat(body: String) {
        val peer = (_state.value.screen as? Screen.Chat)?.peer ?: return
        val trimmed = body.trim()
        if (trimmed.isEmpty()) return

        viewModelScope.launch {
            val reply = core.command("chat.send") {
                put("peer_id", peer.peerId)
                put("body", trimmed)
            }
            // The core persists the message either way — as `sending` when it
            // went out, `failed` when it did not — so reloading history shows
            // the true state rather than an optimistic echo.
            loadHistory(peer.peerId)
            if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
        }
    }

    // ── Invites ───────────────────────────────────────────────────────────

    fun generateInvite(copyToClipboard: Boolean = false) = viewModelScope.launch {
        _state.update { it.copy(busy = true) }
        val reply = core.command("invite.generate")
        val url = reply.string("invite_url").orEmpty()
        if (!reply.ok || url.isBlank()) {
            _state.update {
                it.copy(busy = false, error = reply.errorText ?: "Couldn't build an invite.")
            }
            return@launch
        }
        if (copyToClipboard) copyPlain("Invite", url)
        showInvite(url)
    }

    /**
     * Leave [url] on screen and ask for its QR rows.
     *
     * The symbol is that same link. A second invite is not minted for it.
     */
    private fun showInvite(url: String) {
        _state.update { it.copy(busy = false, inviteUrl = url, inviteQr = null) }
        viewModelScope.launch {
            val reply = core.command("qr.rows") { put("text", url) }
            val rows = if (reply.ok) reply.stringList("rows") else emptyList()
            _state.update { cur ->
                if (cur.inviteUrl == url) cur.copy(inviteQr = rows) else cur
            }
        }
    }

    fun dismissInvite() = _state.update { it.copy(inviteUrl = null, inviteQr = null) }

    /**
     * Answer, decline, or surface a ringing call from the incoming-call
     * notification / full-screen intent.
     *
     * The ViewModel may have been recreated (activity was gone while the
     * service held the session), so the extras re-seed [CallState] first.
     */
    fun handleIncomingCallIntent(intent: android.content.Intent?) {
        val action = intent?.action ?: return
        if (action != IncomingCallNotifier.ACTION_SHOW &&
            action != IncomingCallNotifier.ACTION_ANSWER &&
            action != IncomingCallNotifier.ACTION_DECLINE
        ) {
            return
        }
        val peerId = intent.getStringExtra(IncomingCallNotifier.EXTRA_PEER_ID) ?: return
        val label = intent.getStringExtra(IncomingCallNotifier.EXTRA_PEER_LABEL)
            ?: peerId.take(12)

        if (_state.value.call == null) {
            _state.update {
                it.copy(call = CallState(peerId, label, CallPhase.INCOMING))
            }
        }

        when (action) {
            IncomingCallNotifier.ACTION_ANSWER -> {
                IncomingCallNotifier.cancel(getApplication())
                if (hasMicrophonePermission()) acceptCall()
                // Otherwise leave the overlay up so the mic disclosure can run.
            }
            IncomingCallNotifier.ACTION_DECLINE -> rejectCall()
            IncomingCallNotifier.ACTION_SHOW -> { /* overlay is enough */ }
        }
    }

    private fun hasMicrophonePermission(): Boolean =
        ContextCompat.checkSelfPermission(
            getApplication(),
            Manifest.permission.RECORD_AUDIO,
        ) == PackageManager.PERMISSION_GRANTED

    // ── Calls ─────────────────────────────────────────────────────────────

    /**
     * Place a call.
     *
     * The caller must already hold RECORD_AUDIO; the UI asks for it before
     * getting here, because the foreground service can only claim the
     * microphone type once the permission is actually granted.
     */
    fun startCall(peer: Peer) {
        // Claim the microphone service type first. Doing it after capture
        // starts does not retroactively legalise it - Android just feeds
        // silence once the app is no longer foreground.
        CoreService.setMediaActive(getApplication(), microphone = true, camera = false)
        enterVoiceRoute()

        _state.update {
            it.copy(call = CallState(peer.peerId, peer.label, CallPhase.OUTGOING))
        }

        viewModelScope.launch {
            val reply = core.command("call.start") {
                put("peer_id", peer.peerId)
                put("voice_activation", settings.voiceActivation)
            }
            if (!reply.ok) {
                _state.update { it.copy(call = null, error = reply.errorText) }
                CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
            }
        }
    }

    fun acceptCall() {
        val call = _state.value.call ?: return
        IncomingCallNotifier.cancel(getApplication())
        CoreService.setMediaActive(getApplication(), microphone = true, camera = false)
        _state.update { it.copy(call = call.copy(phase = CallPhase.ACTIVE)) }

        viewModelScope.launch {
            val reply = core.command("call.accept") { put("peer_id", call.peerId) }
            if (!reply.ok) {
                _state.update { it.copy(call = null, error = reply.errorText) }
                CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
            }
        }
    }

    fun rejectCall() {
        val call = _state.value.call ?: return
        IncomingCallNotifier.cancel(getApplication())
        _state.update { it.copy(call = null) }
        viewModelScope.launch { core.command("call.reject") { put("peer_id", call.peerId) } }
    }

    fun endCall() {
        val call = _state.value.call ?: return
        IncomingCallNotifier.cancel(getApplication())
        _state.update { it.copy(call = null) }
        dropCallVideo(call.peerId)
        viewModelScope.launch {
            core.command("call.end") { put("peer_id", call.peerId) }
            CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
            leaveVoiceRoute()
        }
    }

    fun toggleMute() = setMuted(!_state.value.muted)

    /**
     * Move voice between the earpiece and the loudspeaker.
     *
     * Persisted, so the next call opens the way the last one ended. Takes
     * effect immediately when a session is live and is applied on the next
     * [enterVoiceRoute] otherwise.
     */
    fun setSpeakerphone(on: Boolean) {
        settings.speakerphone = on
        audioRouter.setSpeakerphone(on)
        _state.update { it.copy(speakerphone = on) }
    }

    /** Claim the call audio route for a session that is starting. */
    private fun enterVoiceRoute() {
        audioRouter.activate(settings.speakerphone)
        _state.update {
            it.copy(
                speakerphone = settings.speakerphone,
                headsetAttached = audioRouter.headsetAttached(),
            )
        }
    }

    /**
     * Hand the route back, but only once nothing else needs it — a call and
     * room voice can overlap, and releasing on the first to end would drop the
     * survivor back onto the media route mid-session.
     */
    private fun leaveVoiceRoute() {
        val s = _state.value
        if (s.call == null && !s.roomVoiceActive) {
            audioRouter.release()
            _state.update { it.copy(headsetAttached = false) }
        }
    }

    // ── Rooms ─────────────────────────────────────────────────────────────

    fun selectTab(tab: HomeTab) = _state.update { it.copy(tab = tab) }

    fun toggleShowHiddenRooms() =
        _state.update { it.copy(showHiddenRooms = !it.showHiddenRooms) }

    fun toggleShowBlockedPeers() =
        _state.update { it.copy(showBlockedPeers = !it.showBlockedPeers) }

    /**
     * Show or hide a room in this device's list.
     *
     * Local only - the room stays on the supernode and other members are
     * unaffected. Hiding is per profile, so the desktop keeps its own view.
     */
    fun setRoomHidden(room: Room, hidden: Boolean) = viewModelScope.launch {
        val reply = core.command(if (hidden) "room.hide" else "room.unhide") {
            put("supernode_id", room.supernodeId)
            put("room_id", room.roomId)
        }
        if (!reply.ok) {
            _state.update { it.copy(error = reply.errorText) }
            return@launch
        }

        val name = room.roomName.ifBlank { "room" }
        _state.update {
            it.copy(
                notice = if (hidden) "Hid $name" else "Restored $name",
                // Keep revealed rooms on screen after un-hiding one, so a
                // sweep of several does not close the list out from under you.
                showHiddenRooms = it.showHiddenRooms,
            )
        }
        refreshRooms()
    }

    /**
     * Delete a room from this device.
     *
     * The room stays for everyone else. [clearHistory] also deletes the
     * messages stored here. Show hidden cannot bring a deleted room back;
     * joining it again with an invite can.
     */
    fun deleteRoom(room: Room, clearHistory: Boolean) {
        if (room.roomId == "default") return
        val inThisVoice = _state.value.voiceRoom?.roomId == room.roomId
        if (inThisVoice) leaveRoomVoice()
        val open = (_state.value.screen as? Screen.RoomChat)?.room
        if (open?.roomId == room.roomId) closeRoom()
        setRoomMessageAlerts(room, false)
        viewModelScope.launch {
            val reply = core.command("room.delete") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
                put("clear_history", clearHistory)
            }
            if (!reply.ok) {
                // The room may already be gone from the store when clearing
                // its history is what failed. Refresh either way.
                _state.update { it.copy(error = reply.errorText) }
                refreshRooms()
                return@launch
            }
            val name = room.roomName.ifBlank { "room" }
            _state.update {
                it.copy(
                    notice = if (clearHistory) {
                        "Removed $name and its chat history"
                    } else {
                        "Removed $name"
                    },
                )
            }
            refreshRooms()
        }
    }

    /**
     * Another of our devices removed these rooms, and the core has already
     * dropped them from the store and unsubscribed their chat. Leave and close
     * them the way [deleteRoom] does.
     */
    private fun forgetRoomsRemovedElsewhere(event: JsonObject) {
        val removed = event["removed"] as? JsonArray ?: return
        for (item in removed) {
            val roomId = (item as? JsonObject)?.stringOrEmpty("room_id").orEmpty()
            if (roomId.isEmpty() || roomId == "default") continue
            if (_state.value.voiceRoom?.roomId == roomId) leaveRoomVoice()
            val open = (_state.value.screen as? Screen.RoomChat)?.room
            if (open?.roomId == roomId) closeRoom()
            if (roomId in settings.roomMessageAlerts) {
                setRoomMessageAlerts(Room(roomId = roomId), false)
            }
        }
    }

    /**
     * Open a room: join it, then subscribe to its chat.
     *
     * Order matters — the supernode only forwards room chat to peers it has
     * admitted, so subscribing first would silently receive nothing.
     */
    /**
     * Turn message alerts on or off for one room.
     *
     * Enabling does not badge history already stored: those rows are marked
     * read, and only a message that arrives afterwards counts.
     */
    fun setRoomMessageAlerts(room: Room, enabled: Boolean) {
        if (room.roomId.isEmpty()) return
        val next = settings.roomMessageAlerts.toMutableSet().apply {
            if (enabled) add(room.roomId) else remove(room.roomId)
        }
        settings.roomMessageAlerts = next
        RoomMessageNotifier.cancel(getApplication(), room.roomId)
        _state.update {
            it.copy(
                prefs = it.prefs.copy(roomMessageAlerts = next),
                roomUnread = it.roomUnread - room.roomId,
            )
        }
        viewModelScope.launch {
            core.command("room.mark_read") { put("room_id", room.roomId) }
        }
    }

    /**
     * The activity came to the foreground. A room already on screen has been
     * read, so its shade notification goes away. Other rooms keep theirs
     * until they are opened.
     */
    fun onBroughtToFront() {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return
        clearRoomAlert(room.roomId)
    }

    /** Open the room named by a message-alert notification, once it is listed. */
    fun handleRoomAlertIntent(intent: Intent?) {
        if (intent?.action != RoomMessageNotifier.ACTION_OPEN) return
        val roomId = intent.getStringExtra(RoomMessageNotifier.EXTRA_ROOM_ID).orEmpty()
        if (roomId.isEmpty()) return
        pendingAlertRoomId = roomId
        pendingAlertSupernodeId =
            intent.getStringExtra(RoomMessageNotifier.EXTRA_SUPERNODE_ID).orEmpty()
        RoomMessageNotifier.cancel(getApplication(), roomId)
        openPendingAlertRoom()
    }

    private fun openPendingAlertRoom() {
        val roomId = pendingAlertRoomId ?: return
        val screen = _state.value.screen
        if (screen is Screen.Unlock || screen is Screen.Terms) return
        val room = roomForAlert(_state.value.rooms, roomId, pendingAlertSupernodeId) ?: return
        pendingAlertRoomId = null
        pendingAlertSupernodeId = ""
        openRoom(room)
    }

    private fun clearRoomAlert(roomId: String) {
        if (roomId.isEmpty()) return
        RoomMessageNotifier.cancel(getApplication(), roomId)
        _state.update { state ->
            if (roomId !in state.roomUnread) state
            else state.copy(roomUnread = state.roomUnread - roomId)
        }
        viewModelScope.launch {
            core.command("room.mark_read") { put("room_id", roomId) }
        }
    }

    private fun appInForeground(): Boolean =
        ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)

    /**
     * True the first time this room message is seen.
     *
     * A cluster delivers the same frame once per member. Alerting each copy
     * would stack the badge and the shade.
     */
    private fun claimRoomMessage(key: String): Boolean {
        if (key.isEmpty()) return true
        if (key in seenRoomMessages) return false
        seenRoomMessages.addLast(key)
        while (seenRoomMessages.size > 256) seenRoomMessages.removeFirst()
        return true
    }

    fun openRoom(room: Room) {
        clearRoomAlert(room.roomId)
        _state.update {
            it.copy(
                screen = Screen.RoomChat(room),
                roomMessages = emptyList(),
                roomMembers = emptyList(),
                roomChatMembers = emptyList(),
                roomJoined = false,
            )
        }

        viewModelScope.launch {
            // History first: it is local, so it paints immediately instead of
            // leaving the room blank until the supernode admits us.
            loadRoomHistory(room)

            // Opening a room is text, as on the desktop. `room.join` is an SFU
            // voice join, which listed a reader under Voice here while the
            // desktop showed them under Text. Voice still joins from
            // [joinRoomVoice]. Subscribe does not clear a voice flag, and a
            // leave here would also drop the room key when this device is not
            // the one that joined, so a stuck flag clears on the next real
            // leave or when this connection drops.
            val subscribed = core.command("room.chat.subscribe") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
            }
            if (!subscribed.ok) {
                _state.update { it.copy(error = subscribed.errorText) }
            }
        }
    }

    /**
     * Load a room's stored history.
     *
     * Room chat *is* persisted — under the same conversation key the desktop
     * writes — so a room opened on the phone shows what was said on the
     * desktop and vice versa.
     */
    private suspend fun loadRoomHistory(room: Room) {
        historyAccess.withLock {
            val identity = _state.value.identity.publicId
            // The room id identifies a room on whichever supernode hosts it, except
            // the built-in one every node hosts, whose history the core keys by node.
            val reply = core.command("room.history") {
                put("room_id", room.roomId)
                put("supernode_id", room.supernodeId)
            }
            if (!reply.ok || _state.value.identity.publicId != identity || (_state.value.screen as? Screen.RoomChat)?.room?.key != room.key) return@withLock

            val history = reply.decodeList<ChatMessage>(core, "messages").map {
                RoomMessage(
                    messageId = it.id,
                    // `sender`, not `peerId`: for a room message the conversation
                    // key is the room itself, so reading the author off it gave
                    // every message in the room the same sender.
                    senderId = it.sender,
                    senderHandle = it.senderHandle,
                    body = it.body,
                    timestamp = it.timestamp,
                    isSelf = it.isSelf || it.sender.sameIdentityAs(_state.value.identity.publicId),
                    kind = it.kind,
                    attachmentName = it.attachmentName,
                    attachmentPath = it.attachmentPath,
                    sizeStr = it.sizeStr,
                )
            }
            _state.update { it.copy(roomMessages = history) }
            refreshAvatars(history.map { msg -> msg.senderId }.distinct())
        }
    }

    fun closeRoom() {
        pendingVoiceJoin = null
        val room = (_state.value.screen as? Screen.RoomChat)?.room
        // Voice deliberately survives closing the view. Reading another room —
        // or none — is navigation, not hanging up, and the persistent rail is
        // what keeps a live session reachable from wherever the user goes. The
        // mic therefore stays claimed; only an explicit leave releases it.
        val leavingVoiceRoom =
            _state.value.roomVoiceActive && _state.value.voiceRoom?.roomId == room?.roomId
        _state.update {
            it.copy(
                screen = Screen.Home,
                roomMessages = emptyList(),
                roomMembers = emptyList(),
                roomChatMembers = emptyList(),
                roomJoined = false,
            )
        }
        if (room == null) return

        viewModelScope.launch {
            // Deliberately no room.chat.unsubscribe here. Closing the view
            // is not leaving the room, and unsubscribing on the way out is
            // what removed us from the roster and let the remaining member
            // rotate the group key without us. The desktop keeps every room
            // it can see subscribed regardless of which one is selected;
            // leaving for real goes through hiding or removing the room.
            //
            // `room.leave` is skipped while voice is live in this same room:
            // it drops the SFU membership the voice session is riding on, so
            // sending it here is what used to end the call on a back press.
            if (!leavingVoiceRoom) {
                core.command("room.leave") {
                    put("supernode_id", room.supernodeId)
                    put("room_id", room.roomId)
                }
            }
        }
    }

    /**
     * Start sending voice into the open room.
     *
     * Joining a room's chat and joining its voice are separate: room mode
     * redirects outbound Opus through the supernode instead of to individual
     * peers, and has to be set before capture starts.
     */
    /** A room whose voice to join once the supernode admits us, by [Room.key]. */
    private var pendingVoiceJoin: String? = null

    /**
     * Join [room]'s voice from anywhere — the Rooms tree's Join, or the voice
     * dock. Voice rides the room's own session, so the room is opened first
     * and voice joins once the supernode has admitted us, exactly as the room
     * screen's own button waits for that.
     */
    fun joinVoiceIn(room: Room) {
        val s = _state.value
        val open = (s.screen as? Screen.RoomChat)?.room
        if (open?.key == room.key && s.roomJoined) {
            joinRoomVoice()
            return
        }
        if (open?.key != room.key) openRoom(room)
        pendingVoiceJoin = room.key
    }

    fun joinRoomVoice() {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return
        CoreService.setMediaActive(getApplication(), microphone = true, camera = false)
        enterVoiceRoute()

        viewModelScope.launch {
            // Voice rides the room join, and leaving voice dropped it, so join
            // again first: rejoining from the same open room would otherwise
            // send audio without being in the room's voice. A node that still
            // has us simply keeps us.
            val join = core.command("room.join") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
                put("invite_token", room.inviteToken)
            }
            if (!join.ok) {
                _state.update { it.copy(error = join.errorText) }
                CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
                leaveVoiceRoute()
                return@launch
            }
            val reply = core.command("room.voice.join") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
            }
            if (reply.ok) {
                _state.update {
                    it.copy(
                        roomVoiceActive = true,
                        muted = false,
                        voiceRoom = VoiceRoom(room.supernodeId, room.roomId, room.roomName),
                    )
                }
                // Even when it is empty: until told otherwise a room's
                // supernode forwards every camera, and on a phone that is
                // downlink spent on pictures nobody opened.
                publishWatchedVideo()
            } else {
                _state.update { it.copy(error = reply.errorText) }
                CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
                leaveVoiceRoute()
            }
        }
    }

    fun leaveRoomVoice() {
        val voice = _state.value.voiceRoom
        // Speaking edges stop with the session; a ring left on would lie.
        _state.update { it.copy(roomVoiceActive = false, voiceRoom = null, speakingPeers = emptySet()) }
        keepVideoOnlyFor(_state.value.call?.peerId)
        viewModelScope.launch {
            core.command("room.voice.leave")
            // `room.voice.leave` only stops local audio. Our voice membership
            // at the supernode is the room join, so leaving has to say so:
            // without this the node, and every member's tree, listed us in
            // voice until the room screen happened to close, and hanging up
            // from the Rooms tree never left at all. This is the desktop's
            // leave: SfuLeave to every cluster member, with text chat kept
            // subscribed, then a fresh list so the rosters redraw.
            if (voice != null) {
                core.command("room.leave") {
                    put("supernode_id", voice.supernodeId)
                    put("room_id", voice.roomId)
                }
                core.command("room.request_list") { put("supernode_id", voice.supernodeId) }
            }
            CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
            leaveVoiceRoute()
        }
    }

    /**
     * Start sending local video.
     *
     * The caller must already have bound CameraX — the native side waits a few
     * seconds for a first frame to learn the capture size and fails if none
     * arrives, so binding after this would race that timeout.
     *
     * `peerId` targets a direct call; `null` sends into the current room.
     */
    fun startVideo(peerId: String?) = viewModelScope.launch {
        CoreService.setMediaActive(
            getApplication(),
            microphone = _state.value.call != null || _state.value.roomVoiceActive,
            camera = true,
        )

        val reply = core.command("video.start") {
            if (peerId != null) put("peer_id", peerId)
            put("device_id", settings.cameraDeviceId)
        }
        if (reply.ok) {
            _state.update { it.copy(videoActive = true) }
        } else {
            _state.update { it.copy(error = reply.errorText) }
            CoreService.setMediaActive(
                getApplication(),
                microphone = _state.value.call != null || _state.value.roomVoiceActive,
                camera = false,
            )
        }
    }

    /** Stop local video. Idempotent; the core accepts "off" when already off. */
    fun stopVideo(peerId: String?) = viewModelScope.launch {
        _state.update { it.copy(videoActive = false) }
        core.command("video.stop") {
            if (peerId != null) put("peer_id", peerId)
        }
        CoreService.setMediaActive(
            getApplication(),
            microphone = _state.value.call != null || _state.value.roomVoiceActive,
            camera = false,
        )
    }

    /**
     * Open or close [peerId]'s video — the voice rail's and call card's
     * "Watch video". The core is told the whole set each time.
     */
    fun toggleWatchVideo(peerId: String) {
        if (_state.value.isIdentityBlocked(peerId)) return
        _state.update {
            val key = peerId.videoKey()
            val watched = if (it.watching(peerId)) {
                it.watchedVideo.filterNot { id -> id.videoKey() == key }
            } else {
                it.watchedVideo + peerId
            }
            it.copy(watchedVideo = watched, stalledVideo = it.stalledVideo - key)
        }
        publishWatchedVideo()
    }

    /** Serialises [publishWatchedVideo], so a stale set can never land last. */
    private val watchPublish = Mutex()

    /**
     * Send the watched set to the core.
     *
     * The set is read inside the lock rather than captured by the caller: two
     * quick toggles then publish in order, and whichever runs last sends the
     * current set rather than the one it started with.
     */
    private fun publishWatchedVideo() {
        viewModelScope.launch {
            watchPublish.withLock {
                val ids = _state.value.watchedVideo
                core.command("video.watch") {
                    putJsonArray("peer_ids") { ids.forEach { add(it) } }
                }
            }
        }
    }

    /**
     * Drop every watched peer except [peerId] — what survives leaving room
     * voice is the direct call, if one is running.
     */
    private fun keepVideoOnlyFor(peerId: String?) {
        val before = _state.value.watchedVideo
        _state.update {
            // Only the watched set: camera state outlives voice, because the
            // SFU membership it arrives through does. See streamingStillPresent.
            it.copy(watchedVideo = it.watchedVideo.filter { id -> peerId != null && id == peerId })
        }
        if (_state.value.watchedVideo != before) publishWatchedVideo()
    }

    /** A call ended: stop watching its peer, keep whatever the room had open. */
    private fun dropCallVideo(peerId: String) {
        val before = _state.value.watchedVideo
        _state.update {
            it.copy(
                watchedVideo = it.watchedVideo.filterNot { id -> id == peerId },
                // The caller has already cleared the call, so this drops the
                // call peer unless a room we hold still lists them.
                streamingPeers = it.streamingStillPresent(),
            )
        }
        if (_state.value.watchedVideo != before) publishWatchedVideo()
    }

    /**
     * Forget watched room peers who left voice, so their decoder is freed and
     * a rejoin does not reopen a tile the user may no longer want.
     */
    private fun pruneWatchedToVoiceRoom() {
        val s = _state.value
        val voice = s.voiceRoom ?: return
        // Every node's roster for this room: a cluster homes one room on
        // several members, and each knows only its own attachments.
        val present = s.roomVoiceRosters.roomMembersUnion(voice.roomId, s.rosterScope(voice))
            .map { it.videoKey() }
            .toSet()
        val callPeer = s.call?.peerId
        val kept = s.watchedVideo.filter { it == callPeer || it.videoKey() in present }
        if (kept != s.watchedVideo) {
            _state.update { it.copy(watchedVideo = kept) }
            publishWatchedVideo()
        }
    }

    /**
     * Mute a member for this listener only, or set how loud they play.
     *
     * The desktop's `setPeerAudioPref`: the mixer applies it and nothing is
     * sent to the member.
     */
    fun setPeerAudio(peerId: String, muted: Boolean, volume: Int) {
        val key = peerId.videoKey()
        if (key.isEmpty()) return
        val pref = PeerAudioPref(muted, volume.coerceIn(0, 200))
        _state.update { it.copy(peerAudio = it.peerAudio + (key to pref)) }
        viewModelScope.launch {
            core.command("audio.peer_pref") {
                put("peer_id", peerId)
                put("muted", pref.muted)
                put("volume", pref.volume)
            }
        }
    }

    /** Mute the microphone. Applies to a direct call or room voice alike. */
    fun setMuted(muted: Boolean) {
        _state.update { it.copy(muted = muted, call = it.call?.copy(muted = muted)) }
        viewModelScope.launch { core.command("audio.set_muted") { put("muted", muted) } }
    }

    fun sendRoomChat(body: String) {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return
        val trimmed = body.trim()
        if (trimmed.isEmpty()) return

        viewModelScope.launch {
            val reply = core.command("room.chat.send") {
                put("supernode_id", room.supernodeId)
                put("room_id", room.roomId)
                put("body", trimmed)
            }
            // Same contract as sendChat: the core persists the message either
            // way, so reloading shows its true state. Nothing arrives to
            // prompt this on its own - the supernode skips the author when it
            // fans a room frame out, so a sender never receives its own
            // message back.
            loadRoomHistory(room)
            if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
        }
    }

    /**
     * True when an event belongs to the room currently on screen.
     *
     * A sibling of the room's cluster can deliver the frame, so a `default`
     * event matches when its supernode is in the open room's cluster. Another
     * cluster's public room uses the same id and must not match. Any other
     * room id is unique and matches on that id alone.
     */
    private fun isOpenRoom(event: JsonObject): Boolean {
        val room = (_state.value.screen as? Screen.RoomChat)?.room ?: return false
        return eventMatchesOpenRoom(
            room,
            _state.value.rooms,
            event.stringOrEmpty("room_id"),
            event.stringOrEmpty("supernode_id"),
        )
    }

    fun acceptInvite(url: String) = viewModelScope.launch {
        val trimmed = url.trim()
        if (trimmed.isEmpty()) return@launch

        if (!core.isRunning) {
            pendingInvite = trimmed
            _state.update { it.copy(notice = "Invite saved — unlock to accept it") }
            return@launch
        }

        val reply = core.command("invite.accept") { put("invite_url", trimmed) }
        if (!reply.ok) _state.update { it.copy(error = reply.errorText) }
    }

    /**
     * Enter a room reached through an invite embed's "Join Room" button.
     *
     * Switches to the Rooms tab so backing out of the room lands there
     * instead of wherever the invite was accepted from — a direct chat, or
     * another room's chat.
     */
    fun joinRoomFromInvite(roomId: String) {
        val room = _state.value.rooms.firstOrNull { it.roomId == roomId } ?: return
        selectTab(HomeTab.ROOMS)
        openRoom(room)
    }

    /**
     * Offer [memberId], a member of room [roomId], to become trusted peers.
     *
     * The core seals a fresh invite to them; they are asked before anything
     * is trusted. The outcome arrives as `trust_invite_result`.
     */
    fun sendTrustInvite(roomId: String, memberId: String) = viewModelScope.launch {
        if (roomId.isEmpty() || memberId.isEmpty()) return@launch
        val key = memberId.videoKey()
        _state.update { it.copy(trustInvites = it.trustInvites + (key to "pending")) }
        val reply = core.command("room.trust_invite") {
            put("room_id", roomId)
            put("member_id", memberId)
        }
        if (!reply.ok) {
            _state.update { it.copy(trustInvites = it.trustInvites - key, error = reply.errorText) }
        }
    }

    /** Answer the offer on screen; accepting redeems its invite like a pasted link. */
    fun answerTrustOffer(accept: Boolean) {
        val offer = _state.value.trustOffers.firstOrNull() ?: return
        _state.update { it.copy(trustOffers = it.trustOffers.drop(1)) }
        if (accept) acceptInvite(offer.inviteUrl)
    }

    fun dismissError() = _state.update { it.copy(error = null, notice = null) }

    // ── Events ────────────────────────────────────────────────────────────

    private fun onCoreEvent(event: JsonObject) {
        when (event.eventName()) {
            "peer_connected" -> {
                val id = event.stringOrEmpty("peer_id")
                _state.update {
                    it.withPresence(
                        direct = it.directPeers + id,
                        // Any live peer session means we are reachable; the
                        // relay/direct distinction refines it below.
                        connectionMode = maxOf(it.connectionMode, ConnectionMode.RELAY),
                    )
                }
            }

            "peer_disconnected" -> {
                val id = event.stringOrEmpty("peer_id")
                // Only the direct session ended. A fresh relayed announce still
                // means the peer is up, so the dot is left to the union. The
                // direct sample must go with the session, or a relayed row
                // would keep showing that peer's old round trip.
                _state.update {
                    it.withPresence(direct = it.directPeers - id)
                        .copy(peerStats = it.peerStats - id.videoKey())
                }
            }

            "session_state" -> {
                val direct = event.stringOrEmpty("chat_path") == "direct"
                _state.update {
                    it.copy(
                        connectionMode = if (direct) ConnectionMode.DIRECT else it.connectionMode,
                    )
                }
            }

            "supernode_connected" -> {
                val id = event.stringOrEmpty("supernode_id")
                _state.update {
                    it.copy(
                        connectionMode = maxOf(it.connectionMode, ConnectionMode.RELAY),
                        connectedSupernodes = it.connectedSupernodes + id.trimEnd('='),
                    )
                }
                // Rejoin every room we hold on this node, not just the one on
                // screen. Membership is not a view state: being a member of
                // only the open room meant every other member saw us leave the
                // moment we backed out, and a room we were the last one in got
                // its group key rotated to an epoch we were never offered.
                // The desktop and headless clients have always done this on
                // connect.
                if (id.isNotEmpty()) {
                    viewModelScope.launch {
                        core.command("room.resubscribe_all") { put("supernode_id", id) }
                        refreshRooms()
                    }
                }
            }

            // The node's operator title names its row in the Rooms list, and
            // it can arrive after the list was first drawn.
            "supernode_info" -> if (event.stringOrEmpty("title").isNotBlank()) refreshRooms()

            "supernode_disconnected" -> {
                val id = event.stringOrEmpty("supernode_id").trimEnd('=')
                _state.update {
                    it.copy(
                        connectionMode = ConnectionMode.OFFLINE,
                        connectedSupernodes = it.connectedSupernodes - id,
                        nodeStats = it.nodeStats - id,
                    )
                }
            }

            "connection_stats" -> {
                val (peerId, stats) = event.connectionStats() ?: return@onCoreEvent
                val key = peerId.videoKey()
                if (key.isEmpty()) return@onCoreEvent
                _state.update { state ->
                    when {
                        // A supernode check comes first: its id must not land
                        // in the peer map, where a chat row would read it as
                        // that person's own direct ping.
                        state.knowsSupernode(peerId) ->
                            state.copy(nodeStats = state.nodeStats + (key to stats))
                        state.knowsPeer(peerId) || state.directPeers.containsPeer(peerId) -> {
                            // File the sample under every spelling of this
                            // person. The chat is opened by the list's hex
                            // id, and a stats tick can arrive under the
                            // public id.
                            val keys = buildSet {
                                add(key)
                                for (peer in state.peers) {
                                    if (peer.isSupernode) continue
                                    val same = peer.peerId == peerId ||
                                        peer.peerId.videoKey() == key ||
                                        (peer.identityPub.isNotEmpty() && peer.identityPub.videoKey() == key)
                                    if (!same) continue
                                    add(peer.peerId.videoKey())
                                    peer.identityPub.videoKey().takeIf { it.isNotEmpty() }?.let { add(it) }
                                }
                            }.filter { it.isNotEmpty() }
                            state.copy(peerStats = state.peerStats + keys.associateWith { stats })
                        }
                        else -> state
                    }
                }
            }

            "own_devices_online" ->
                _state.update { it.copy(ownDevicesOnline = event.number("count").toInt()) }

            // Chat is already persisted by the core before this arrives, so
            // reloading is enough — there is no separate in-memory append that
            // could disagree with the store.
            "chat_message", "chat_ack", "chat_send_failed" -> {
                val peerId = event.stringOrEmpty("peer_id")
                val open = (_state.value.screen as? Screen.Chat)?.peer
                if (open != null && open.peerId == peerId) {
                    viewModelScope.launch {
                        loadHistory(peerId)
                        if (appInForeground()) {
                            core.command("chat.mark_read") { put("peer_id", peerId) }
                        }
                    }
                }
            }

            "call_request" -> {
                val peerId = event.stringOrEmpty("peer_id")
                // Prefer the stored handle over the raw id - an incoming call
                // screen showing 44 characters of base64 tells nobody who is
                // calling.
                val label = _state.value.peers
                    .firstOrNull { it.peerId == peerId }?.label
                    ?: peerId.take(12)
                _state.update {
                    // A second inbound call while one is up is not a feature
                    // yet; keep the first rather than silently switching.
                    if (it.call != null) it
                    else it.copy(call = CallState(peerId, label, CallPhase.INCOMING))
                }
                if (_state.value.call?.peerId == peerId) {
                    IncomingCallNotifier.show(getApplication(), peerId, label)
                }
            }

            "call_accepted" -> {
                IncomingCallNotifier.cancel(getApplication())
                _state.update { s ->
                    s.call?.let { s.copy(call = it.copy(phase = CallPhase.ACTIVE)) } ?: s
                }
            }

            "call_ended" -> {
                IncomingCallNotifier.cancel(getApplication())
                // Stop the camera too: a call that ends with video still
                // running leaves the capture thread holding the device and the
                // camera indicator lit with nothing to send to.
                if (_state.value.videoActive) {
                    viewModelScope.launch { core.command("video.stop") }
                }
                val ended = _state.value.call?.peerId
                _state.update { it.copy(call = null, videoActive = false) }
                if (ended != null) dropCallVideo(ended)
                CoreService.setMediaActive(getApplication(), microphone = false, camera = false)
            }

            // Speaking edges from the call controller: who to ring in the
            // Rooms tree. Edge-triggered, so these are few, unlike levels.
            "remote_speaking" -> {
                val key = event.stringOrEmpty("peer_id").videoKey()
                if (key.isEmpty()) return@onCoreEvent
                val speaking = event.boolean("speaking", false)
                _state.update {
                    it.copy(
                        speakingPeers = if (speaking) it.speakingPeers + key else it.speakingPeers - key,
                    )
                }
            }

            "local_speaking" -> {
                val key = _state.value.identity.publicId.videoKey()
                if (key.isEmpty()) return@onCoreEvent
                val speaking = event.boolean("speaking", false)
                _state.update {
                    it.copy(
                        speakingPeers = if (speaking) it.speakingPeers + key else it.speakingPeers - key,
                    )
                }
            }

            "peer_video_state" -> {
                val key = event.stringOrEmpty("peer_id").videoKey()
                if (key.isEmpty()) return@onCoreEvent
                val active = event.boolean("active", false)
                _state.update {
                    it.copy(
                        streamingPeers = if (active) it.streamingPeers + key else it.streamingPeers - key,
                        stalledVideo = it.stalledVideo - key,
                    )
                }
            }

            // Both come from the native decoder, only for watched peers.
            "peer_video_size" -> {
                val key = event.stringOrEmpty("peer_id").videoKey()
                val size = VideoSize(
                    event.number("width").toInt(),
                    event.number("height").toInt(),
                )
                if (key.isEmpty() || size.width <= 0 || size.height <= 0) return@onCoreEvent
                _state.update { it.copy(videoSizes = it.videoSizes + (key to size)) }
            }

            "peer_video_stalled" -> {
                val key = event.stringOrEmpty("peer_id").videoKey()
                val stalled = event.boolean("stalled", false)
                _state.update {
                    it.copy(
                        stalledVideo = if (stalled) it.stalledVideo + key else it.stalledVideo - key,
                    )
                }
            }

            // A capture that stopped on its own - the camera was revoked, or
            // CameraX unbound. The core has already released its side; the UI
            // has to stop claiming video is live.
            "video_ended" -> {
                _state.update {
                    if (!it.videoActive) it
                    else it.copy(
                        videoActive = false,
                        notice = "Camera stopped: ${event.stringOrEmpty("reason")}",
                    )
                }
                CameraCapture.stop()
                CoreService.setMediaActive(
                    getApplication(),
                    microphone = _state.value.call != null || _state.value.roomVoiceActive,
                    camera = false,
                )
            }

            "invite_accepted" -> {
                _state.update { it.copy(notice = "Peer added") }
                refreshPeers()
            }

            "invite_failed" ->
                _state.update { it.copy(error = event.string("reason") ?: "invite failed") }

            "identity_block_result" -> {
                val error = event.stringOrEmpty("error")
                if (error.isNotEmpty()) {
                    _state.update { it.copy(error = error) }
                    return@onCoreEvent
                }
                val id = event.stringOrEmpty("public_id").trimEnd('=')
                val blocked = event["blocked"]?.jsonPrimitive?.booleanOrNull == true
                if (blocked) {
                    val call = _state.value.call
                    if (call != null && (_state.value.peers.firstOrNull { it.peerId == call.peerId }?.identityPub ?: call.peerId).trimEnd('=') == id) endCall()
                    _state.update { s -> s.copy(
                        watchedVideo = s.watchedVideo.filterNot { it.trimEnd('=') == id },
                        trustOffers = s.trustOffers.filterNot { it.senderId.trimEnd('=') == id },
                    ) }
                    publishWatchedVideo()
                }
                _state.update { it.copy(notice = if (blocked) "Person blocked on this device." else "Person unblocked.") }
                refreshPeers()
                if (blocked && event.boolean("purge_messages", false)) purgeBlockedMessages(id)
            }
            "trust_invite_received" -> {
                val offer = TrustOffer(
                    senderId = event.stringOrEmpty("sender_id"),
                    handle = event.stringOrEmpty("handle"),
                    roomId = event.stringOrEmpty("room_id"),
                    inviteUrl = event.stringOrEmpty("invite_url"),
                    receivedAtMs = System.currentTimeMillis(),
                )
                if (offer.senderId.isEmpty() || offer.inviteUrl.isEmpty()) return@onCoreEvent
                refreshAvatars(listOf(offer.senderId))
                _state.update { s ->
                    // A newer offer from the same person replaces theirs in
                    // place: the older invite may already have expired.
                    val at = s.trustOffers.indexOfFirst { it.senderId == offer.senderId }
                    val next = if (at >= 0) {
                        s.trustOffers.toMutableList().also { it[at] = offer }
                    } else {
                        s.trustOffers + offer
                    }
                    s.copy(trustOffers = next)
                }
            }

            "trust_invite_result" -> {
                val key = event.stringOrEmpty("member_id").videoKey()
                val error = event.stringOrEmpty("error")
                _state.update {
                    if (error.isEmpty()) {
                        it.copy(trustInvites = it.trustInvites + (key to "sent"))
                    } else {
                        it.copy(trustInvites = it.trustInvites - key, error = "Invite not sent: $error")
                    }
                }
            }

            "device_routing_unsupported" ->
                _state.update { it.copy(error = "This node needs an update before it can connect multiple devices using one identity.") }

            // Paired with an "outdated": false event once that device updates or
            // the room's rosters are dropped; only the warning needs surfacing.
            "own_device_outdated" ->
                if (event.boolean("outdated", true)) {
                    _state.update { it.copy(error = "Another device signed in as you is running an older DoubleSlash. Room chat is paused until it is updated.") }
                }

            // Carries the canonical peer id (the core resolves the sender's
            // identity key to it), so it matches the ids the peer list uses.
            "presence_updated" -> {
                val id = event.stringOrEmpty("peer_id")
                val present = event.stringOrEmpty("status") != "offline"
                _state.update {
                    it.withPresence(
                        relay = if (present) {
                            it.relayPresentPeers + id
                        } else {
                            it.relayPresentPeers - id
                        },
                    )
                }
            }

            "handle_updated" -> refreshPeers()

            // `rooms_synced`: another of our devices sent rooms this one lacked,
            // or removed some (`removed`).
            "rooms_synced" -> {
                forgetRoomsRemovedElsewhere(event)
                refreshRooms()
            }

            // `room_list`: a supernode listed its rooms, now saved by the core.
            "room_created", "room_list" -> refreshRooms()

            // An accepted room link is ready: enter that room, as the desktop
            // does, once `room.list` has it.
            "room_invite_ready" -> {
                val roomId = event.stringOrEmpty("room_id")
                if (roomId.isNotEmpty()) {
                    pendingInviteRoom = roomId to event.stringOrEmpty("supernode_id")
                }
                refreshRooms()
            }

            // A node named its siblings. The session already stored the roster,
            // so `room.list` will group it. Union it into the open room first:
            // the next frame can arrive before that command returns. The event
            // lists siblings and omits the reporting node.
            "cluster_members" -> {
                val host = event.stringOrEmpty("supernode_id")
                val members = event.stringList("members")
                _state.update { state ->
                    val rooms = roomsWithClusterMembers(state.rooms, host, members)
                    val screen = when (val open = state.screen) {
                        is Screen.RoomChat -> {
                            val fresh = resolveOpenRoom(open.room, rooms)
                            if (fresh != open.room) Screen.RoomChat(fresh) else open
                        }
                        else -> state.screen
                    }
                    state.copy(rooms = rooms, screen = screen)
                }
                refreshRooms()
            }

            // Our own offers echo back as events too; only an inbound one is
            // a question for the user.
            "file_offered" -> {
                val offeredId = event.stringOrEmpty("transfer_id")
                val offeredName = transferFileName(event.stringOrEmpty("rel_path"))
                val offeredSize = event.number("size").toLong()
                if (offeredId.isNotEmpty()) {
                    _state.update {
                        it.copy(
                            transferFacts = it.transferFacts + (
                                offeredId to TransferFacts(
                                    sizeBytes = offeredSize.coerceAtLeast(0L),
                                    name = offeredName,
                                )
                            ),
                        )
                    }
                }
                if (!event.isSelfEvent()) {
                    _state.update {
                        it.copy(
                            fileOffer = FileOffer(
                                transferId = offeredId,
                                peerId = event.stringOrEmpty("peer_id"),
                                name = event.stringOrEmpty("rel_path"),
                                size = offeredSize,
                                // Room offers carry the hosting supernode; 1:1
                                // offers leave it empty.
                                isRoom = event.stringOrEmpty("supernode_id").isNotBlank(),
                            ),
                        )
                    }
                    // The core has already put the offer in the room's history
                    // (including one from our own desktop), so the open room
                    // picks up its bubble here. `peer_id` is the room id on a
                    // room offer.
                    val room = (_state.value.screen as? Screen.RoomChat)?.room
                    if (room != null &&
                        event.stringOrEmpty("supernode_id").isNotBlank() &&
                        event.stringOrEmpty("peer_id") == room.roomId
                    ) {
                        viewModelScope.launch { loadRoomHistory(room) }
                    }
                }
            }

            "file_progress" -> {
                val id = event.stringOrEmpty("transfer_id")
                val progress = event.number("progress").toFloat()
                val now = SystemClock.elapsedRealtime()
                _state.update {
                    val facts = it.transferFacts[id]
                    val prev = it.transfers[id] ?: LiveTransfer()
                    it.copy(
                        transfers = it.transfers + (
                            id to prev.observe(
                                progress = progress,
                                sizeBytes = facts?.sizeBytes ?: 0L,
                                nowMs = now,
                                name = facts?.name.orEmpty(),
                            )
                        ),
                        fileRetries = it.fileRetries - id,
                    )
                }
            }

            "file_complete" -> {
                val id = event.stringOrEmpty("transfer_id")
                val path = event.stringOrEmpty("path")
                val name = event.stringOrEmpty("rel_path")
                _state.update {
                    it.copy(
                        transfers = it.transfers - id,
                        transferFacts = it.transferFacts - id,
                        fileRetries = it.fileRetries - id,
                        // Only a received file can be saved out; our own
                        // completed upload is already on this device.
                        savedFile = if (path.isNotBlank()) SavedFile(name, path) else it.savedFile,
                    )
                }
                (_state.value.screen as? Screen.Chat)?.let { chat ->
                    viewModelScope.launch { loadHistory(chat.peer.peerId) }
                }
                // A room download is recorded in the room's history too.
                (_state.value.screen as? Screen.RoomChat)?.let { roomScreen ->
                    viewModelScope.launch { loadRoomHistory(roomScreen.room) }
                }
            }

            "file_failed" -> {
                val id = event.stringOrEmpty("transfer_id")
                val reason = event.stringOrEmpty("reason").ifBlank { "transfer failed" }
                // A retryable failure kept the partial. The bubble offers
                // Retry; a hard failure still uses the error line.
                if (event.boolean("retryable", false) && id.isNotEmpty()) {
                    _state.update {
                        it.copy(
                            transfers = it.transfers - id,
                            fileRetries = it.fileRetries + (id to reason),
                        )
                    }
                } else {
                    _state.update {
                        it.copy(
                            transfers = it.transfers - id,
                            transferFacts = it.transferFacts - id,
                            fileRetries = it.fileRetries - id,
                            error = reason,
                        )
                    }
                }
            }

            "room_chat_message" -> {
                if (!claimRoomMessage(roomMessageKey(event))) return@onCoreEvent
                val roomId = event.stringOrEmpty("room_id")
                val sender = event.stringOrEmpty("sender_id")
                val open = isOpenRoom(event)
                val alerting = roomId.isNotEmpty() &&
                    roomId in _state.value.prefs.roomMessageAlerts
                // On screen and in front: the user is reading it. Otherwise
                // an enabled room alerts the way a direct message does — a
                // badge when the room is not open, and a notification when
                // the app is not in front.
                val looking = open && appInForeground()
                if (alerting && !looking) {
                    val count = (_state.value.roomUnread[roomId] ?: 0) + 1
                    _state.update { it.copy(roomUnread = it.roomUnread + (roomId to count)) }
                }
                // The core stores every room message as delivered. A room the
                // user is reading should not stay unread for a later enable.
                if (looking && roomId.isNotEmpty()) {
                    viewModelScope.launch {
                        core.command("room.mark_read") {
                            put("room_id", roomId)
                            put("supernode_id", event.stringOrEmpty("supernode_id"))
                        }
                    }
                }
                if (!open) return@onCoreEvent
                val message = RoomMessage(
                    messageId = event.stringOrEmpty("message_id"),
                    senderId = sender,
                    senderHandle = event.stringOrEmpty("sender_handle"),
                    body = event.stringOrEmpty("body"),
                    timestamp = event.number("timestamp"),
                    isSelf = sender.sameIdentityAs(_state.value.identity.publicId),
                )
                refreshAvatars(listOf(sender))
                _state.update {
                    // The supernode can legitimately deliver a room frame more
                    // than once when we are attached to several cluster
                    // members, so fold on message id rather than appending.
                    if (it.roomMessages.any { existing -> existing.messageId == message.messageId }) {
                        it
                    } else {
                        it.copy(roomMessages = it.roomMessages + message)
                    }
                }
            }

            "room_members_changed" -> {
                val members = event.stringList("members")
                val chatMembers = event.stringList("chat_members")
                // Record every room's roster, not just the open one. Rosters
                // arrive for everything we subscribe to, and discarding the
                // rest is why the room list could only show a count after you
                // opened the room. Padding spellings of one node collapse, so
                // a stale voice snapshot cannot outlive the text-only update.
                val supernodeId = event.stringOrEmpty("supernode_id")
                val roomId = event.stringOrEmpty("room_id")
                _state.update {
                    val next = it.copy(
                        roomVoiceRosters = it.roomVoiceRosters.withNodeRoster(supernodeId, roomId, members),
                        roomTextRosters = it.roomTextRosters.withNodeRoster(supernodeId, roomId, chatMembers),
                    )
                    next.copy(streamingPeers = next.streamingStillPresent())
                }
                // The persistent voice rail draws faces, and it is visible from
                // screens that never load a room. Fetching here — for every
                // roster, not just the open room's — is what makes an avatar
                // present the moment the rail appears. Already-known ids are
                // filtered out inside, so this is cheap to call on each change.
                // Text-only members too: the room's member sheet lists them.
                refreshAvatars(members + chatMembers)
                pruneWatchedToVoiceRoom()
                if (!isOpenRoom(event)) return@onCoreEvent
                // Membership arriving at all means the supernode admitted us.
                _state.update {
                    it.copy(
                        roomMembers = members,
                        roomChatMembers = chatMembers,
                        roomJoined = true,
                    )
                }
                val open = (_state.value.screen as? Screen.RoomChat)?.room
                if (open != null && pendingVoiceJoin == open.key && !_state.value.roomVoiceActive) {
                    pendingVoiceJoin = null
                    joinRoomVoice()
                }
            }

            "room_join_rejected" -> {
                val reason = event.stringOrEmpty("reason")
                if (reason == "room_secret_rotated") {
                    val voice = _state.value.voiceRoom
                    val roomId = event.stringOrEmpty("room_id")
                    val inVoice = voice?.roomId == roomId
                    if (inVoice) leaveRoomVoice()
                    if (inVoice || isOpenRoom(event)) {
                        pendingVoiceJoin = null
                        _state.update { it.copy(error = "The owner reset room invites. Ask for a new invite.") }
                    }
                    return@onCoreEvent
                }
                if (!isOpenRoom(event)) return@onCoreEvent
                pendingVoiceJoin = null
                _state.update {
                    it.copy(error = event.string("reason") ?: "the room refused the join")
                }
            }

            "room_failed_over" -> {
                // The cluster presents as one supernode, so a failover is a
                // move rather than a leave: re-point the open room at the
                // sibling that took it over instead of tearing the view down.
                // Another cluster's `default` is a different room.
                val open = (_state.value.screen as? Screen.RoomChat)?.room ?: return@onCoreEvent
                if (!isOpenRoom(event)) return@onCoreEvent
                val moved = open.copy(supernodeId = event.stringOrEmpty("supernode_id"))
                _state.update {
                    it.copy(screen = Screen.RoomChat(moved), notice = "Room moved to another node")
                }
            }
        }
    }

    /**
     * Compare two identity ids ignoring base64 padding.
     *
     * Ids reach the client from two directions with different encodings — the
     * relay path uses URL-safe base64 *without* padding while SFU and
     * signaling use the padded form — so a byte comparison misses matches
     * intermittently depending on which path delivered the frame.
     */
    private fun String.sameIdentityAs(other: String): Boolean =
        trimEnd('=') == other.trimEnd('=')

    override fun onCleared() {
        super.onCleared()
        // Deliberately not stopping the core: the foreground service owns its
        // lifetime so a rotation or a backgrounded app does not drop sessions.
    }
}
