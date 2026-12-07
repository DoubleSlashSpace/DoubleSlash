package com.doubleslash.client

import com.doubleslash.client.ui.TreeFold
import com.doubleslash.client.ui.TreeRow
import com.doubleslash.client.ui.buildRoomTree
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Covers what the Rooms tree says about each member: in voice or not, whether
 * their video is ours to watch, and whether their actions offer a chat or a
 * trust invite.
 *
 * Rosters carry base64 `public_id`s, padded on some paths and not on others,
 * while the peer list is keyed by hex id. A miss in either direction offers an
 * invite to someone already trusted, or a chat with someone who is not.
 */
class MemberListTest {

    private val friend = Peer(peerId = "0a1b2c", identityPub = "RnJpZW5k==")
    private val blocked = Peer(peerId = "0d0e0f", identityPub = "QmxvY2tlZA", blocked = true)
    private val node = Peer(peerId = "node", identityPub = "Tm9kZQ", isSupernode = true)

    private val state = AppState(
        identity = IdentityInfo(publicId = "TWU="),
        peers = listOf(friend, blocked, node),
    )

    @Test
    fun `a trusted peer is found across the padding difference`() {
        assertEquals(friend, state.trustedPeer("RnJpZW5k"))
        assertEquals(friend, state.trustedPeer("RnJpZW5k=="))
    }

    @Test
    fun `a room invite can be bound to a person, not a block or a node`() {
        val revoked = Peer(peerId = "revoked", identityPub = "UmV2b2tlZA", revoked = true)
        val contacts = (state.peers + revoked).inviteContacts()
        assertEquals(listOf(friend), contacts)
    }

    @Test
    fun `blocked peers, supernodes and strangers are not trusted`() {
        assertNull(state.trustedPeer("QmxvY2tlZA"))
        assertNull(state.trustedPeer("Tm9kZQ"))
        assertNull(state.trustedPeer("U3RyYW5nZXI"))
    }

    private val room = Room(roomId = "room", roomName = "Room", supernodeId = "nodeA")

    /** The member rows the tree shows for [room], with the text leaf open. */
    private fun members(
        voice: List<String>,
        text: List<String>,
        voiceRoom: VoiceRoom?,
    ): List<TreeRow.Member> = buildRoomTree(
        rooms = listOf(room),
        voiceRosters = mapOf("nodeA:room" to voice),
        textRosters = mapOf("nodeA:room" to text),
        reading = room,
        voiceRoom = voiceRoom,
        fold = TreeFold(leaves = mapOf("${room.key}:voice" to true, "${room.key}:text" to true)),
    ).filterIsInstance<TreeRow.Member>()

    @Test
    fun `a text-only member is listed apart and is not in our session`() {
        val rows = members(voice = emptyList(), text = listOf("RnJpZW5k"), voiceRoom = VoiceRoom("nodeA", "room", "Room"))
        val m = rows.single()
        assertFalse(m.voice)
        assertFalse(m.inSession)
    }

    @Test
    fun `a voice member is in our session only when our voice is in that room`() {
        val voice = listOf("RnJpZW5k==")
        // Nobody is left text-only, so the open text leaf lists the same voice roster.
        val here = members(voice, voice, VoiceRoom("nodeA", "room", "Room"))
        val voiceRow = here.single { it.voice }
        val textRow = here.single { !it.voice }
        assertTrue(voiceRow.inSession)
        assertFalse(textRow.inSession)
        assertEquals(voiceRow.id, textRow.id)
        val reading = members(voice, voice, voiceRoom = null).single()
        assertTrue(reading.voice)
        assertFalse(reading.inSession)
    }

    @Test
    fun `someone in voice is not listed again under text only`() {
        // The chat roster carries voice members too, padded differently here.
        val rows = members(voice = listOf("RnJpZW5k=="), text = listOf("RnJpZW5k", "UmVhZGVy"), voiceRoom = null)
        assertEquals(listOf(true, false), rows.map { it.voice })
        assertEquals("UmVhZGVy", rows.last().id)
    }

    @Test
    fun `invites are offered only from a room we are in`() {
        val rows = members(voice = listOf("U3RyYW5nZXI"), text = emptyList(), voiceRoom = null)
        assertTrue(rows.single().canInvite)
        val elsewhere = buildRoomTree(
            rooms = listOf(room),
            voiceRosters = mapOf("nodeA:room" to listOf("U3RyYW5nZXI")),
            textRosters = emptyMap(),
            reading = null,
            voiceRoom = null,
            fold = TreeFold(leaves = mapOf("${room.key}:voice" to true, "${room.key}:text" to true)),
        ).filterIsInstance<TreeRow.Member>().single()
        assertFalse(elsewhere.canInvite)
    }

    @Test
    fun `a padded voice snapshot does not keep someone in voice after a text-only update`() {
        // The same node, once with padding and once without. The later snapshot
        // is text only. The union must not keep the stale voice list.
        val voice = mapOf("nodeA=:room" to listOf("TWU="))
            .withNodeRoster("nodeA", "room", emptyList())
        val text = emptyMap<String, List<String>>()
            .withNodeRoster("nodeA=", "room", listOf("TWU"))
        assertEquals(emptyList<String>(), voice.roomMembersUnion(room))
        val rows = buildRoomTree(
            rooms = listOf(room),
            voiceRosters = voice,
            textRosters = text,
            reading = room,
            voiceRoom = null,
            fold = TreeFold(leaves = mapOf("${room.key}:voice" to true, "${room.key}:text" to true)),
        ).filterIsInstance<TreeRow.Member>()
        assertEquals(listOf(false), rows.map { it.voice })
        assertEquals("TWU", rows.single().id)
    }

    @Test
    fun `replacing one node's roster keeps the other node's members`() {
        val voice = mapOf(
            "nodeA=:room" to listOf("TWU="),
            "nodeB:room" to listOf("RnJpZW5k"),
        ).withNodeRoster("nodeA", "room", emptyList())
        assertEquals(listOf("RnJpZW5k"), voice.roomMembersUnion("room", setOf("nodeA", "nodeB")))
    }

    @Test
    fun `a room's members are unioned across every node that reported them`() {
        // A cluster: the phone joined via node A, the streaming desktop via B.
        val rosters = mapOf(
            "nodeA:room" to listOf("UGhvbmU=", "RnJpZW5k"),
            "nodeB:room" to listOf("RnJpZW5k==", "RGVza3RvcA"),
            "nodeA:other" to listOf("U3RyYW5nZXI"),
        )
        assertEquals(
            listOf("UGhvbmU=", "RnJpZW5k", "RGVza3RvcA"),
            rosters.roomMembersUnion(room.copy(cluster = listOf("nodeA=", "nodeB"))),
        )
    }

    @Test
    fun `an unrelated node's public room is not this room`() {
        // Every supernode hosts `default`. We are on two unrelated nodes and
        // someone sits in voice on the other one only: our node's row must not
        // list them, or joining it reaches nobody.
        val ours = Room(roomId = "default", supernodeId = "vetNode=", nodeId = "vetNode=", cluster = listOf("vetNode="))
        val theirs = Room(roomId = "default", supernodeId = "ubuA", nodeId = "ubuA", cluster = listOf("ubuA", "ubuB"))
        val voice = mapOf(
            "vetNode:default" to emptyList(),
            "ubuB:default" to listOf("RnJpZW5k"),
        )
        assertEquals(emptyList<String>(), voice.roomMembersUnion(ours))
        assertEquals(listOf("RnJpZW5k"), voice.roomMembersUnion(theirs))
        val rows = buildRoomTree(
            rooms = listOf(ours),
            voiceRosters = voice,
            textRosters = emptyMap(),
            reading = ours,
            voiceRoom = null,
            fold = TreeFold(leaves = mapOf("${ours.key}:voice" to true)),
        )
        assertTrue(rows.none { it is TreeRow.Member })
        assertEquals(0, rows.filterIsInstance<TreeRow.RoomNode>().single().voiceCount)
    }

    @Test
    fun `voice in one cluster's public room is not voice in another's`() {
        val ours = Room(roomId = "default", supernodeId = "vetNode", cluster = listOf("vetNode"))
        val voice = VoiceRoom("ubuB", "default", "Public")
        assertFalse(voice.isVoiceOf(ours))
        assertTrue(voice.isVoiceOf(ours.copy(cluster = listOf("ubuA", "ubuB"), supernodeId = "ubuA")))
        val listed = AppState(
            rooms = listOf(ours, ours.copy(supernodeId = "ubuA", cluster = listOf("ubuA", "ubuB="))),
        )
        assertEquals(setOf("ubuA", "ubuB"), listed.rosterScope(voice))
    }

    @Test
    fun `a default message matches its cluster including a sibling`() {
        val ours = Room(
            roomId = "default",
            supernodeId = "nodeA",
            cluster = listOf("nodeA", "nodeA2"),
        )
        assertTrue(isRoomEvent(ours, "default", "nodeA2"))
        assertTrue(isRoomEvent(ours, "default", "nodeA="))
        assertFalse(isRoomEvent(ours, "default", "nodeB"))
        assertFalse(isRoomEvent(ours, "default", ""))
        assertTrue(isRoomEvent(ours.copy(roomId = "room-x"), "room-x", "nodeB"))
        assertFalse(isRoomEvent(ours, "other", "nodeA"))
    }

    @Test
    fun `an open room uses the latest roster for its cluster`() {
        val opened = Room(
            roomId = "default",
            supernodeId = "nodeA",
            cluster = listOf("nodeA"),
        )
        val listed = opened.copy(cluster = listOf("nodeA", "nodeA2"))
        val other = Room(
            roomId = "default",
            supernodeId = "nodeB",
            cluster = listOf("nodeB"),
        )
        val rooms = listOf(listed, other)
        val resolved = resolveOpenRoom(opened, rooms)
        assertTrue("nodeA2" in resolved.rosterScope)
        assertTrue(isRoomEvent(resolved, "default", "nodeA2"))
        assertFalse(isRoomEvent(opened, "default", "nodeA2"))
        assertFalse(isRoomEvent(resolved, "default", "nodeB"))
        assertTrue(eventMatchesOpenRoom(opened, rooms, "default", "nodeA2"))
        assertFalse(eventMatchesOpenRoom(opened, rooms, "default", "nodeB"))
        assertEquals(opened, resolveOpenRoom(opened, listOf(other)))
    }

    @Test
    fun `a cluster_members roster reaches the open room before the next list`() {
        val opened = Room(
            roomId = "default",
            supernodeId = "nodeA=",
            cluster = listOf("nodeA="),
        )
        val other = Room(
            roomId = "default",
            supernodeId = "nodeB",
            cluster = listOf("nodeB"),
        )
        val fromHost = roomsWithClusterMembers(
            listOf(opened, other),
            "nodeA",
            listOf("nodeA2="),
        )
        val resolved = resolveOpenRoom(opened, fromHost)
        assertEquals(listOf("nodeA=", "nodeA2="), resolved.cluster)
        assertTrue(eventMatchesOpenRoom(opened, fromHost, "default", "nodeA2"))
        assertFalse(eventMatchesOpenRoom(opened, fromHost, "default", "nodeB"))
        assertEquals(other, fromHost[1])

        // The reporting node is the new sibling. Its members omit itself and
        // name the host the open room already has.
        val fromSibling = roomsWithClusterMembers(
            listOf(opened, other),
            "nodeA2",
            listOf("nodeA"),
        )
        assertTrue("nodeA2" in resolveOpenRoom(opened, fromSibling).rosterScope)
        assertEquals(other.cluster, fromSibling[1].cluster)
        assertEquals(
            opened,
            roomsWithClusterMembers(listOf(opened), "", listOf("nodeA2")).single(),
        )
    }

    @Test
    fun `an alert opens the cluster that delivered it`() {
        val a = Room(
            roomId = "default",
            roomName = "A",
            supernodeId = "nodeA",
            cluster = listOf("nodeA", "nodeA2="),
        )
        val b = Room(
            roomId = "default",
            roomName = "B",
            supernodeId = "nodeB",
            nodeId = "nodeB",
            cluster = listOf("nodeB", "nodeB2"),
        )
        val rooms = listOf(a, b)
        assertEquals("B", roomForAlert(rooms, "default", "nodeB2")?.roomName)
        assertEquals("A", roomForAlert(rooms, "default", "nodeA=")?.roomName)
        assertNull(roomForAlert(rooms, "default", "nodeC"))
        assertEquals("A", roomForAlert(listOf(a), "default", "")?.roomName)
        assertNull(roomForAlert(rooms, "default", ""))
        val unique = Room(roomId = "room-x", supernodeId = "nodeA")
        assertEquals(unique, roomForAlert(listOf(unique, b), "room-x", "elsewhere"))
    }

    @Test
    fun `a stranger is not trusted whatever the padding`() {
        assertNull(state.trustedPeer("U3RyYW5nZXI="))
        assertNull(state.trustedPeer("U3RyYW5nZXI"))
    }
}
