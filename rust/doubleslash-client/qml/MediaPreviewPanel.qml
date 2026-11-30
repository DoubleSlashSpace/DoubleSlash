// MediaPreviewPanel.qml — Plays a local video or audio file with Qt Multimedia.
//
// The WebEngine preview cannot play these: Chromium refuses a file:// source
// from an injected page, and the Qt WebEngine binaries are built without
// H.264 and AAC, the codecs of nearly every .mp4. Qt Multimedia's FFmpeg
// backend decodes them, so MainWindow opens playable media here and keeps
// FilePreviewPanel for documents. Nothing leaves the machine: the source is
// always a local file.
//
// The file has `import QtMultimedia`, so build.rs compiles it into the qrc only
// when Qt Multimedia is present; MainWindow loads it by URL and falls back
// when it is absent.

import QtQuick
import QtQuick.Controls.Material
import QtQuick.Layouts
import QtMultimedia
import DoubleSlash.Client 1.0

Item {
    id: root

    signal closeRequested()

    /// Absolute path to the file to play. Changing it loads that file and
    /// starts playback; an empty path stops it.
    property string filePath: ""

    readonly property string fileName: root.filePath.length > 0
        ? root.filePath.replace(/\\/g, "/").split("/").pop()
        : ""

    property alias mediaPlayer: player
    readonly property bool playing: player.playbackState === MediaPlayer.PlayingState
    readonly property bool failed: player.error !== MediaPlayer.NoError
    readonly property bool loading: !root.failed
        && (player.mediaStatus === MediaPlayer.LoadingMedia
            || player.mediaStatus === MediaPlayer.StalledMedia)
    /// Sound only (an .mp3, or a video file without a picture track).
    readonly property bool audioOnly: !root.failed && player.hasAudio && !player.hasVideo

    /// A file URL for `path`, with each segment percent-encoded so a space,
    /// `#` or `?` in a name stays part of the path. Handles drive paths
    /// (Z:\a b\c.mp4), POSIX paths (/home/x.mp4) and UNC shares (\\host\s\x).
    function fileUrl(path) {
        var p = ("" + path).replace(/\\/g, "/")
        if (p === "")
            return ""
        var parts = p.split("/")
        for (var i = 0; i < parts.length; i++) {
            if (i === 0 && /^[A-Za-z]:$/.test(parts[i]))
                continue
            parts[i] = encodeURIComponent(parts[i])
        }
        var joined = parts.join("/")
        if (joined.indexOf("//") === 0)
            return "file:" + joined
        if (joined.charAt(0) === "/")
            return "file://" + joined
        return "file:///" + joined
    }

    /// 0:07, 12:34, 1:02:05.
    function formatTime(ms) {
        var total = Math.max(0, Math.floor((ms || 0) / 1000))
        var h = Math.floor(total / 3600)
        var m = Math.floor((total % 3600) / 60)
        var s = total % 60
        var ss = (s < 10 ? "0" : "") + s
        if (h > 0)
            return h + ":" + (m < 10 ? "0" : "") + m + ":" + ss
        return m + ":" + ss
    }

    function togglePlay() {
        if (root.failed || root.filePath === "")
            return
        if (root.playing)
            player.pause()
        else
            player.play()
    }

    function seekBy(deltaMs) {
        if (!player.seekable)
            return
        player.setPosition(Math.max(0, Math.min(player.duration, player.position + deltaMs)))
    }

    function openExternally() {
        if (root.filePath !== "")
            Qt.openUrlExternally(root.fileUrl(root.filePath))
    }

    // The path last handed to the player. `player.source` reads back decoded,
    // so it cannot be compared with fileUrl().
    property string _loadedPath: ""

    function _load() {
        if (root._loadedPath === root.filePath)
            return
        root._loadedPath = root.filePath
        player.stop()
        player.source = root.fileUrl(root.filePath)
        if (root.filePath !== "")
            player.play()
    }

    onFilePathChanged: root._load()
    Component.onCompleted: root._load()
    // Hidden behind Settings, or by the loader: sound must not carry on
    // from a panel nobody can see.
    onVisibleChanged: if (!visible && root.playing) player.pause()
    Component.onDestruction: player.stop()

    focus: true
    Keys.onSpacePressed: root.togglePlay()
    Keys.onLeftPressed: root.seekBy(-5000)
    Keys.onRightPressed: root.seekBy(5000)
    Keys.onEscapePressed: root.closeRequested()

    MediaPlayer {
        id: player
        videoOutput: videoOut
        audioOutput: AudioOutput {
            id: audioOut
            // Squared, so the slider's middle sounds like the middle.
            volume: volumeSlider.value * volumeSlider.value
            muted: muteButton.checked
        }
    }

    Rectangle {
        anchors.fill: parent
        color: Theme.bg0
        clip: true

        Rectangle {
            id: headerBar
            anchors { top: parent.top; left: parent.left; right: parent.right }
            height: Theme.touchTarget
            color: Theme.bg1

            RowLayout {
                anchors {
                    fill: parent
                    leftMargin: Theme.spacingMd
                    rightMargin: Theme.spacingSm
                }
                spacing: Theme.spacingSm

                Label {
                    Layout.fillWidth: true
                    text: root.fileName || qsTr("Media Preview")
                    color: Theme.text
                    font.pixelSize: Theme.fontSizeCaption
                    font.bold: true
                    elide: Text.ElideMiddle
                }

                IconButton {
                    icon.source: Icons.resolve("qrc:/qt/qml/DoubleSlash/Client/icons/globe.svg")
                    icon.width: Theme.iconPx(14)
                    icon.height: Theme.iconPx(14)
                    icon.color: Theme.accent
                    flat: true
                    implicitWidth: Theme.controlHeight
                    implicitHeight: Theme.controlHeight
                    Accessible.name: qsTr("Open in system application")
                    ToolTip.text: qsTr("Open in system application")
                    ToolTip.visible: hovered
                    onClicked: root.openExternally()
                }

                IconButton {
                    icon.source: Icons.resolve("qrc:/qt/qml/DoubleSlash/Client/icons/close.svg")
                    icon.width: Theme.iconPx(12)
                    icon.height: Theme.iconPx(12)
                    icon.color: Theme.muted
                    flat: true
                    implicitWidth: Theme.controlHeight
                    implicitHeight: Theme.controlHeight
                    Accessible.name: qsTr("Close preview")
                    ToolTip.text: qsTr("Close preview")
                    ToolTip.visible: hovered
                    onClicked: root.closeRequested()
                }
            }
        }

        // The picture, or what stands in for it.
        Rectangle {
            id: surface
            anchors {
                top: headerBar.bottom
                left: parent.left; right: parent.right
                bottom: controlBar.top
            }
            color: "black"

            VideoOutput {
                id: videoOut
                anchors.fill: parent
                fillMode: VideoOutput.PreserveAspectFit
                visible: !root.failed && !root.audioOnly
            }

            Column {
                anchors.centerIn: parent
                spacing: Theme.spacingSm
                visible: root.audioOnly

                Glyph {
                    anchors.horizontalCenter: parent.horizontalCenter
                    source: Icons.resolve("qrc:/qt/qml/DoubleSlash/Client/icons/speaker.svg")
                    color: Theme.muted
                    sourceSize.width: Theme.iconPx(40)
                    sourceSize.height: Theme.iconPx(40)
                    width: Theme.iconPx(40)
                    height: Theme.iconPx(40)
                }
            }

            SquareBusyIndicator {
                anchors.centerIn: parent
                running: root.loading
                visible: running
            }

            MouseArea {
                anchors.fill: parent
                enabled: !root.failed
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                    root.forceActiveFocus()
                    root.togglePlay()
                }
            }

            ColumnLayout {
                id: errorState
                objectName: "mediaError"
                anchors.centerIn: parent
                width: Math.min(parent.width - Theme.spacingXl * 2, 320)
                spacing: Theme.spacingMd
                visible: root.failed

                Glyph {
                    Layout.alignment: Qt.AlignHCenter
                    source: Icons.resolve("qrc:/qt/qml/DoubleSlash/Client/icons/warning.svg")
                    color: Theme.danger
                    sourceSize.width: Theme.iconPx(28)
                    sourceSize.height: Theme.iconPx(28)
                    Layout.preferredWidth: Theme.iconPx(28)
                    Layout.preferredHeight: Theme.iconPx(28)
                }
                Label {
                    Layout.alignment: Qt.AlignHCenter
                    text: qsTr("Can't play this file")
                    color: Theme.text
                    font.pixelSize: Theme.fontSizeTitle
                    font.bold: true
                }
                Label {
                    Layout.fillWidth: true
                    visible: text !== ""
                    text: player.errorString
                    color: Theme.muted
                    font.pixelSize: Theme.fontSizeCaption
                    horizontalAlignment: Text.AlignHCenter
                    wrapMode: Text.WrapAtWordBoundaryOrAnywhere
                    maximumLineCount: 3
                    elide: Text.ElideRight
                }
                StyledButton {
                    Layout.alignment: Qt.AlignHCenter
                    text: qsTr("Open in system application")
                    primary: true
                    onClicked: root.openExternally()
                }
            }
        }

        Rectangle {
            id: controlBar
            anchors { left: parent.left; right: parent.right; bottom: parent.bottom }
            height: Theme.barActionSize + Theme.spacingSm
            color: Theme.bg1

            RowLayout {
                anchors {
                    fill: parent
                    leftMargin: Theme.spacingSm
                    rightMargin: Theme.spacingMd
                }
                spacing: Theme.spacingSm
                enabled: !root.failed && root.filePath !== ""

                IconButton {
                    id: playButton
                    objectName: "playPause"
                    icon.source: Icons.resolve(root.playing
                        ? "qrc:/qt/qml/DoubleSlash/Client/icons/pause.svg"
                        : "qrc:/qt/qml/DoubleSlash/Client/icons/play.svg")
                    icon.width: Theme.iconPx(16)
                    icon.height: Theme.iconPx(16)
                    icon.color: Theme.text
                    flat: true
                    Accessible.name: root.playing ? qsTr("Pause") : qsTr("Play")
                    ToolTip.text: (root.playing ? qsTr("Pause") : qsTr("Play")) + " (Space)"
                    ToolTip.visible: hovered
                    onClicked: root.togglePlay()
                }

                Label {
                    objectName: "positionText"
                    text: root.formatTime(seekSlider.pressed ? seekSlider.value : player.position)
                    color: Theme.text
                    font.pixelSize: Theme.fontSizeCaption
                }

                SquareSlider {
                    id: seekSlider
                    Layout.fillWidth: true
                    from: 0
                    to: Math.max(1, player.duration)
                    enabled: player.seekable
                    Accessible.name: qsTr("Position")
                    onMoved: player.setPosition(value)

                    Connections {
                        target: player
                        function onPositionChanged() {
                            if (!seekSlider.pressed)
                                seekSlider.value = player.position
                        }
                    }
                }

                Label {
                    objectName: "durationText"
                    text: root.formatTime(player.duration)
                    color: Theme.muted
                    font.pixelSize: Theme.fontSizeCaption
                }

                IconButton {
                    id: muteButton
                    checkable: true
                    icon.source: Icons.resolve(checked
                        ? "qrc:/qt/qml/DoubleSlash/Client/icons/speaker-off.svg"
                        : "qrc:/qt/qml/DoubleSlash/Client/icons/speaker.svg")
                    icon.width: Theme.iconPx(16)
                    icon.height: Theme.iconPx(16)
                    icon.color: checked ? Theme.danger : Theme.text
                    flat: true
                    Accessible.name: checked ? qsTr("Unmute") : qsTr("Mute")
                    ToolTip.text: checked ? qsTr("Unmute") : qsTr("Mute")
                    ToolTip.visible: hovered
                }

                SquareSlider {
                    id: volumeSlider
                    Layout.preferredWidth: 80
                    from: 0
                    to: 1
                    value: 1
                    Accessible.name: qsTr("Volume")
                }
            }
        }
    }
}
