package com.doubleslash.client

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

/**
 * Typed views over the JSON the core returns.
 *
 * Only the fields the UI actually renders are declared. The parser is
 * configured to ignore the rest, so the core can add fields to a record
 * without breaking an older app build.
 */

@Serializable
data class BlockedPerson(
    @SerialName("public_id") val publicId: String = "",
    val label: String = "",
)

@Serializable
data class Peer(
    @SerialName("peer_id") val peerId: String = "",
    @SerialName("identity_pub") val identityPub: String = "",
    @SerialName("display_name") val displayName: String = "",
    val handle: String = "",
    val blocked: Boolean = false,
    val revoked: Boolean = false,
    @SerialName("is_supernode") val isSupernode: Boolean = false,
    @SerialName("last_seen_at") val lastSeenAt: Double = 0.0,
) {
    /** What to show in a list row when the peer never set a handle. */
    val label: String
        get() = displayName.ifBlank { handle.ifBlank { peerId.take(12) } }
}

/**
 * The name to show for whoever wrote a room message.
 *
 * A room frame carries a handle only when the sender had one set at the time
 * it was written, so an older message - or one from a peer who set their name
 * afterwards - arrives with nothing. Falling straight through to the id then
 * showed a raw `VkR20VqcIw` next to every bubble even though the peer store
 * knew the person perfectly well.
 *
 * Matched on either spelling: room frames carry the base64 `public_id` while
 * peer rows are keyed by the hex `peer_id`, and the padded and un-padded forms
 * of a public_id are the same identity.
 */
fun List<Peer>.roomSenderName(senderId: String, carriedHandle: String): String {
    if (carriedHandle.isNotBlank()) return carriedHandle
    if (senderId.isNotBlank()) {
        val bare = senderId.trimEnd('=')
        val known = firstOrNull { it.identityPub.trimEnd('=') == bare || it.peerId == senderId }
        val name = known?.displayName?.ifBlank { known.handle }.orEmpty()
        if (name.isNotBlank()) return name
    }
    // Nothing better to show. Deliberately last, not the default.
    return senderId.take(10)
}

@Serializable
data class ChatMessage(
    val id: String = "",
    @SerialName("peer_id") val peerId: String = "",
    /**
     * Who wrote it, as their `public_id`.
     *
     * Distinct from [peerId], which is the *conversation* key - for a room
     * message that is the room, not a person. Reading the sender off [peerId]
     * gave every message in a room the same author.
     */
    val sender: String = "",
    val body: String = "",
    val timestamp: Double = 0.0,
    @SerialName("is_self") val isSelf: Boolean = false,
    val status: String = "",
    val kind: String = "text",
    @SerialName("status_note") val statusNote: String = "",
    @SerialName("sender_handle") val senderHandle: String = "",
    /** Display name of an attached file, if this message carries one. */
    @SerialName("attachment_name") val attachmentName: String = "",
    /**
     * Where the attachment is on this device, or empty until it is downloaded.
     *
     * A room file is advertised before any bytes move, so a bubble exists with
     * a name and no path; the path arrives when the transfer completes.
     */
    @SerialName("attachment_path") val attachmentPath: String = "",
    @SerialName("size_str") val sizeStr: String = "",
)

/** Transfer id carried by a file bubble, or null when this message is not one. */
fun transferIdFromMessage(messageId: String): String? =
    messageId.takeIf { it.startsWith("xfer-") }?.removePrefix("xfer-")?.takeIf { it.isNotEmpty() }

@Serializable
data class Room(
    @SerialName("room_id") val roomId: String = "",
    @SerialName("room_name") val roomName: String = "",
    @SerialName("room_type") val roomType: String = "",
    @SerialName("supernode_id") val supernodeId: String = "",
    @SerialName("is_creator") val isCreator: Boolean = false,
    @SerialName("can_reset_invites") val canResetInvites: Boolean = false,
    /**
     * Single-use admission token for a private room.
     *
     * Passed back on join when present; the core decides between a plain join
     * and an invite-gated one, because sending an empty token reads to the
     * supernode as a failed admission rather than an open join.
     */
    @SerialName("invite_token") val inviteToken: String = "",
    @SerialName("space_id") val spaceId: String = "",
    /**
     * Parent node in the Space tree; empty or equal to [spaceId] means the room
     * sits directly under the server rather than inside another room.
     */
    @SerialName("parent_id") val parentId: String = "",
    /**
     * Hidden from the sidebar on this profile.
     *
     * Local-only state that lives in the room store's tombstone list rather
     * than on the entry, so it has to be asked for explicitly - a room list
     * that ignores it shows every room the user has ever seen.
     */
    val hidden: Boolean = false,
    /**
     * The supernode row this room is listed under: a cluster is one row.
     * Grouping only; joins and invites still use [supernodeId].
     */
    @SerialName("node_id") val nodeId: String = "",
    /**
     * Every id of the cluster this room is listed under, as `room.list` groups
     * them. Empty before the core knows any supernode.
     */
    val cluster: List<String> = emptyList(),
) {
    /** A stable key for list rendering: room ids repeat across supernodes. */
    val key: String get() = "$supernodeId/$roomId"

    /**
     * The nodes, padding stripped, whose rosters describe this room: its
     * cluster, and always its host and row. Every supernode hosts the built-in
     * `default` room under that id, so a roster from an unrelated node is a
     * different room and must not be counted here.
     */
    val rosterScope: Set<String>
        get() = (cluster + supernodeId + nodeId)
            .map { it.trimEnd('=') }
            .filter { it.isNotEmpty() }
            .toSet()

    /** The row that heads it, falling back to its host when the core sent none. */
    val listNodeId: String get() = nodeId.ifBlank { supernodeId }
}

/**
 * A supernode as the Rooms list heads it, from `room.list`. A cluster is one
 * node: [members] are every id its rooms may be filed under.
 */
@Serializable
data class RoomNodeInfo(
    @SerialName("node_id") val nodeId: String = "",
    /** The representative's hex `peer_id`, for its avatar. */
    @SerialName("peer_id") val peerId: String = "",
    /** What the row shows: [localName], else [title]. */
    @SerialName("display_name") val displayName: String = "",
    /** This phone's name for the node, or empty. Never sent anywhere. */
    @SerialName("local_name") val localName: String = "",
    /** The operator's title, what an empty [localName] goes back to. */
    val title: String = "",
    val members: List<String> = emptyList(),
) {
    val label: String get() = displayName.ifBlank { nodeId.take(12) }

    /** Any member has a live session. [connected] holds unpadded ids. */
    fun isConnected(connected: Set<String>): Boolean =
        members.any { it.trimEnd('=') in connected } || nodeId.trimEnd('=') in connected
}

/**
 * A message in a room.
 *
 * Rooms are ephemeral on the supernode and room chat is not written to the
 * local chat store, so these live only in memory for the duration of a visit.
 */
data class RoomMessage(
    val messageId: String,
    val senderId: String,
    val senderHandle: String,
    val body: String,
    val timestamp: Double,
    val isSelf: Boolean,
    val kind: String = "text",
    val attachmentName: String = "",
    val attachmentPath: String = "",
    val sizeStr: String = "",
)

/**
 * A supernode we know, with the cluster it fronts for.
 *
 * `decodeList` swallows a decode failure and returns an empty list, so the
 * field names have to match the wire exactly - a mismatch here would show as
 * "no supernodes" rather than an error.
 */
@Serializable
data class SupernodeInfo(
    @SerialName("peer_id") val peerId: String = "",
    @SerialName("identity_pub") val identityPub: String = "",
    @SerialName("display_name") val displayName: String = "",
    @SerialName("cluster_members") val clusterMembers: List<String> = emptyList(),
) {
    /**
     * Nodes in its cluster, itself included. The roster names the node's
     * siblings; a padded and an unpadded id are the same node.
     */
    val clusterSize: Int
        get() = (clusterMembers + identityPub)
            .map { it.trimEnd('=') }
            .filter { it.isNotEmpty() }
            .toSet()
            .size

    /** It, or any member of its cluster, has a live session. [connected] holds unpadded ids. */
    fun isConnected(connected: Set<String>): Boolean =
        (clusterMembers + identityPub).any { it.isNotEmpty() && it.trimEnd('=') in connected }
}

/** Who we are, from `identity.info`. */
@Serializable
data class IdentityInfo(
    @SerialName("public_id") val publicId: String = "",
    @SerialName("peer_id") val peerId: String = "",
    val fingerprint: String = "",
    /** The name peers see for us; empty until one is set. */
    val handle: String = "",
)

/**
 * How the app is currently reaching the network.
 *
 * Mirrors the desktop session banner: the distinction between a direct peer
 * connection and a relayed one is something users act on, so it is surfaced
 * rather than collapsed into "connected".
 */
enum class ConnectionMode { OFFLINE, RELAY, DIRECT }
