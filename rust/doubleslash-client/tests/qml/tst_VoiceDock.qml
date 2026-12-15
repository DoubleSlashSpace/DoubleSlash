import QtQuick
import QtTest
import DoubleSlash.Client 1.0

// The voice dock: where the call is, who in it is sharing video unwatched,
// and the controls — and the Peers | Rooms toggle that sits by the logo.
Item {
    width: 500
    height: 300

    VoiceDock {
        id: dock
        width: 280
        inRoom: true
        contextName: "Gaming › Raid Night"
        connectionMode: "direct"
    }

    SidebarToggle {
        id: toggle
        y: 250
    }

    SignalSpy { id: muteSpy; target: dock; signalName: "muteToggled" }
    SignalSpy { id: openSpy; target: dock; signalName: "openSessionRequested" }
    SignalSpy { id: toggleSpy; target: toggle; signalName: "activated" }
    SignalSpy { id: saveSpy; target: toggle; signalName: "saveRequested" }

    TestCase {
        name: "VoiceDock"
        when: windowShown

        function init() {
            dock.muted = false
            dock.durationSecs = 0
            dock.unwatchedStreamers = []
            muteSpy.clear()
            openSpy.clear()
            toggleSpy.clear()
            toggle.currentIndex = 1
            toggle.saveMode = false
            saveSpy.clear()
        }

        function textShown(item, text) {
            if (item.text === text && item.visible)
                return true
            var kids = item.children || []
            for (var i = 0; i < kids.length; i++) {
                if (textShown(kids[i], text))
                    return true
            }
            return false
        }

        function test_duration_reads_as_a_clock() {
            dock.durationSecs = 754
            compare(dock.durationText, "12:34")
            dock.durationSecs = 3725
            compare(dock.durationText, "01:02:05")
        }

        function test_names_the_room_and_opens_it() {
            verify(textShown(dock, "Gaming › Raid Night"))
            verify(textShown(dock, "Voice connected"))
        }

        function test_unwatched_streamers_are_announced() {
            verify(!textShown(dock, "Sam is sharing video"))
            dock.unwatchedStreamers = ["Sam"]
            verify(textShown(dock, "Sam is sharing video"))
            dock.unwatchedStreamers = ["Sam", "Ruth"]
            verify(textShown(dock, "Sam, Ruth are sharing video"))
        }

        function test_direct_call_says_so() {
            dock.inRoom = false
            dock.callState = "in_call"
            verify(textShown(dock, "In call"))
            dock.callState = "connecting"
            verify(textShown(dock, "Connecting…"))
            dock.inRoom = true
            dock.callState = "idle"
        }

        // Beside the message box: with only status and controls showing, the
        // dock is that box's height plus its bottom margin, so their top
        // edges and rows line up across the window.
        function test_dock_lines_up_with_the_message_box() {
            dock.videoOn = false
            dock.inviteNotice = ""
            compare(dock.implicitHeight, Theme.barHeight + Theme.barMargin)
            // A notice stacks above and grows the dock upward.
            dock.unwatchedStreamers = ["Sam"]
            // The layout settles on its next polish, not synchronously.
            tryVerify(function () { return dock.implicitHeight > Theme.barHeight + Theme.barMargin })
        }

        function test_header_navigation_data() {
            return [
                { tag: "settings", index: 0 },
                { tag: "peers", index: 1 },
                { tag: "rooms", index: 2 }
            ]
        }

        function test_header_navigation(data) {
            var segment = findChild(toggle, "headerTab" + data.index)
            verify(segment !== null)
            mouseClick(segment, segment.width / 2, segment.height / 2)
            compare(toggleSpy.count, 1)
            compare(toggleSpy.signalArguments[0][0], data.index)
            toggle.currentIndex = data.index
            verify(segment.selected)
            for (var i = 0; i < 3; i++)
                compare(findChild(toggle, "headerTab" + i).selected, i === data.index)
        }

        function test_settings_segment_is_icon_only_and_first() {
            var settings = findChild(toggle, "headerTab0")
            var peers = findChild(toggle, "headerTab1")
            var rooms = findChild(toggle, "headerTab2")
            verify(settings.x < peers.x && peers.x < rooms.x)
            verify(!textShown(settings, "Settings"))
            verify(textShown(peers, "Peers"))
            verify(textShown(rooms, "Rooms"))
        }

        function test_gear_saves_while_settings_are_unsaved() {
            toggle.currentIndex = 0
            toggle.saveMode = true
            var gear = findChild(toggle, "headerTab0")
            compare(gear.label, "Save settings")
            mouseClick(gear, gear.width / 2, gear.height / 2)
            compare(saveSpy.count, 1)
            compare(toggleSpy.count, 0)

            toggle.saveMode = false
            compare(gear.label, "Settings")
            mouseClick(gear, gear.width / 2, gear.height / 2)
            compare(saveSpy.count, 1)
            compare(toggleSpy.count, 1)
        }
    }
}
