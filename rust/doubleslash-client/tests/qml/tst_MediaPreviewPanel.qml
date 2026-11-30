import QtQuick
import QtTest
import QtMultimedia
import DoubleSlash.Client 1.0

// The media preview: file URLs survive awkward names, times read as a clock,
// and a file that cannot be played says so and offers the system app instead
// of leaving a black box.
Item {
    width: 480
    height: 320

    MediaPreviewPanel {
        id: panel
        anchors.fill: parent
    }

    SignalSpy { id: closeSpy; target: panel; signalName: "closeRequested" }

    TestCase {
        name: "MediaPreviewPanel"
        when: windowShown

        function init() {
            panel.filePath = ""
            closeSpy.clear()
        }

        function findByName(item, name) {
            if (item.objectName === name)
                return item
            var kids = item.children || []
            for (var i = 0; i < kids.length; i++) {
                var hit = findByName(kids[i], name)
                if (hit)
                    return hit
            }
            return null
        }

        function test_file_urls_keep_awkward_names_in_the_path() {
            compare(panel.fileUrl("Z:\\Current Projects\\clip #1.mp4"),
                    "file:///Z:/Current%20Projects/clip%20%231.mp4")
            compare(panel.fileUrl("C:/a/what?.webm"), "file:///C:/a/what%3F.webm")
            compare(panel.fileUrl("/home/me/Videos/a b.mkv"),
                    "file:///home/me/Videos/a%20b.mkv")
            compare(panel.fileUrl("\\\\nas\\share\\x.mp4"), "file://nas/share/x.mp4")
            compare(panel.fileUrl(""), "")
        }

        function test_times_read_as_a_clock() {
            compare(panel.formatTime(0), "0:00")
            compare(panel.formatTime(7400), "0:07")
            compare(panel.formatTime(754000), "12:34")
            compare(panel.formatTime(3725000), "1:02:05")
            compare(panel.formatTime(-5), "0:00")
        }

        function test_names_the_file_it_loads() {
            panel.filePath = "C:\\nowhere\\Kardashev Flight.mp4"
            compare(panel.fileName, "Kardashev Flight.mp4")
            // A url reads back decoded.
            compare("" + panel.mediaPlayer.source,
                    "file:///C:/nowhere/Kardashev Flight.mp4")
        }

        function test_a_missing_file_offers_the_system_app() {
            panel.filePath = "C:\\nowhere\\does-not-exist-" + Date.now() + ".mp4"
            tryVerify(function() { return panel.failed }, 5000)
            verify(findByName(panel, "mediaError").visible)
            verify(!panel.playing)
            // The controls go inert rather than pretending to play.
            panel.togglePlay()
            verify(!panel.playing)
        }

        function test_clearing_the_path_stops_and_clears_the_error() {
            panel.filePath = "C:\\nowhere\\gone-" + Date.now() + ".mp4"
            tryVerify(function() { return panel.failed }, 5000)
            panel.filePath = ""
            compare("" + panel.mediaPlayer.source, "")
            verify(!panel.playing)
            tryVerify(function() { return !panel.failed }, 2000)
        }

        function test_escape_closes() {
            panel.forceActiveFocus()
            keyClick(Qt.Key_Escape)
            compare(closeSpy.count, 1)
        }
    }
}
