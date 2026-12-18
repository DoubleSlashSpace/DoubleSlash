import QtQuick
import QtQuick.Controls.Material
import QtQuick.Layouts
import DoubleSlash.Client 1.0

Rectangle {
    id: root

    property int currentIndex: 0
    signal sectionActivated(int index)

    Layout.preferredWidth: Theme.sidebarWidth
    Layout.fillHeight: true
    color: Theme.bg1

    ListView {
        id: navList
        anchors.fill: parent
        clip: true
        model: ListModel {
            ListElement { label: "Audio"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/headphone.svg" }
            ListElement { label: "Video"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/video.svg" }
            ListElement { label: "Identity"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/person.svg" }
            ListElement { label: "General"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/gear.svg" }
            ListElement { label: "AI"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/lightning.svg" }
            ListElement { label: "Network"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/globe.svg" }
            ListElement { label: "Security"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/lock.svg" }
            ListElement { label: "Privacy"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/key.svg" }
            ListElement { label: "Diagnostics"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/logs.svg" }
            ListElement { label: "About"; icon: "qrc:/qt/qml/DoubleSlash/Client/icons/info.svg" }
        }

        delegate: Item {
            id: navItem
            width: navList.width
            // 44 at the designed size. The section icon is 20.
            height: Math.max(Theme.touchTarget, Theme.iconPx(20))
            property bool highlighted: index === root.currentIndex
            property bool hovered: navMouse.containsMouse

            Rectangle {
                anchors.fill: parent
                color: navItem.hovered ? Theme.bg3 : "transparent"

                Rectangle {
                    anchors.fill: parent
                    color: Theme.selectedFill()
                    visible: navItem.highlighted
                }

                Rectangle {
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    width: 3
                    height: parent.height - Theme.spacingMd
                    radius: Theme.radiusSm
                    color: Theme.accent
                    visible: navItem.highlighted
                }

                Behavior on color { ColorAnimation { duration: Theme.animFast } }
            }

            RowLayout {
                anchors.fill: parent
                anchors.leftMargin: Theme.spacingLg
                anchors.rightMargin: Theme.spacingSm
                spacing: Theme.spacingSm

                Glyph {
                    source: Icons.resolve(model.icon)
                    sourceSize.width: Theme.iconPx(20)
                    sourceSize.height: Theme.iconPx(20)
                    Layout.preferredWidth: Theme.iconPx(20)
                    Layout.preferredHeight: Theme.iconPx(20)
                    opacity: navItem.highlighted ? 1.0 : 0.72
                }

                Label {
                    Layout.fillWidth: true
                    text: model.label
                    color: navItem.highlighted ? Theme.text : Theme.muted
                    font.pixelSize: Theme.fontSizeBody
                    font.bold: navItem.highlighted
                    verticalAlignment: Text.AlignVCenter
                    elide: Text.ElideRight
                }
            }

            MouseArea {
                id: navMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.sectionActivated(index)
            }

            Accessible.role: Accessible.Button
            Accessible.name: model.label
        }
    }
}
