pragma ComponentBehavior: Bound

// The player window of KDE Plasma (REQ-UI-011, mockup 7). The values and the calls are on `Player` (src/player.rs).
// player.tr() gives the translations: po/extract.py reads the texts of this file.
import QtQuick
import QtQuick.Layouts
import QtQuick.Controls as QQC2
import org.kde.kirigami as Kirigami
import io.github.wireless_cable.Sjurygg

Kirigami.ApplicationWindow {
    id: window

    // A seek or a volume change waits this long for the next one: a drag sends one call (as SETTLE in the GTK window).
    readonly property int settle: 250

    title: player.hasSession && player.deviceIndex >= 0 ? "sjurygg — " + player.devices[player.deviceIndex] : "sjurygg"
    width: Kirigami.Units.gridUnit * 28
    height: Kirigami.Units.gridUnit * 36
    minimumWidth: Kirigami.Units.gridUnit * 20
    pageStack.globalToolBar.style: Kirigami.ApplicationHeaderStyle.None

    // A combo box entry with plain text: the default entry reads markup and makes "&" a mnemonic (B3).
    component PlainItem: QQC2.ItemDelegate {
        id: entry
        required property string modelData
        required property int index
        // The combo box of the entry: its highlighted entry is the current one when the list opens.
        property QQC2.ComboBox box
        width: ListView.view ? ListView.view.width : implicitWidth
        highlighted: box !== null && box.highlightedIndex === index
        Accessible.name: modelData
        contentItem: QQC2.Label {
            text: entry.modelData
            textFormat: Text.PlainText
            elide: Text.ElideRight
        }
    }

    // The text of a combo box, cut with "…" at its width: the Plasma style draws the text, and does not cut it.
    component ElidedText: TextMetrics {
        required property QQC2.ComboBox box
        font: box.font
        text: box.currentText
        elide: Text.ElideRight
        elideWidth: Math.max(0, box.width - Kirigami.Units.gridUnit * 2)
    }

    // REQ-UI-030: the action of the error "ffmpeg is not installed".
    QQC2.Dialog {
        id: ffmpegDialog
        title: player.tr("Install ffmpeg")
        modal: true
        anchors.centerIn: parent
        width: Math.min(window.width - Kirigami.Units.gridUnit * 2, Kirigami.Units.gridUnit * 30)
        standardButtons: QQC2.Dialog.Close
        // The banner with the button goes when the dialog opens: the focus goes to Pause/Resume, or else to Device.
        onClosed: (playButton.enabled ? playButton : deviceBox).forceActiveFocus(Qt.TabFocusReason)
        contentItem: QQC2.TextArea {
            readOnly: true
            selectByMouse: true
            wrapMode: Text.Wrap
            textFormat: TextEdit.PlainText
            font.family: "monospace"
            text: ffmpegDialog.visible ? player.ffmpegHelp() : ""
        }
    }

    // REQ-NET-011: the action of the error "cannot reach this PC". REQ-NET-010: "Open Port" when the daemon offers it.
    QQC2.Dialog {
        id: firewallDialog
        title: player.tr("Open the port")
        modal: true
        anchors.centerIn: parent
        width: Math.min(window.width - Kirigami.Units.gridUnit * 2, Kirigami.Units.gridUnit * 30)
        contentItem: ColumnLayout {
            spacing: Kirigami.Units.largeSpacing
            QQC2.Label {
                Layout.fillWidth: true
                text: player.firewallWhy
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
            }
            QQC2.TextArea {
                Layout.fillWidth: true
                readOnly: true
                selectByMouse: true
                wrapMode: Text.Wrap
                textFormat: TextEdit.PlainText
                font.family: "monospace"
                text: player.firewallCommands
            }
        }
        footer: QQC2.DialogButtonBox {
            standardButtons: QQC2.DialogButtonBox.Close
            QQC2.Button {
                visible: player.canOpenPort
                text: player.tr("Open Port")
                QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.AcceptRole
            }
        }
        onAccepted: player.openFirewallPort()
    }

    Player {
        id: player
        onFirewallOpen: firewallDialog.open()
        onFirewallClose: firewallDialog.close()
        // ponytail: no XDG activation token for a later start; Wayland can refuse the focus and only mark the task.
        onRaiseWindow: {
            window.show();
            window.raise();
            window.requestActivate();
        }
    }

    // `--self-check`: when the session shows, print the values of the window and end.
    Timer {
        interval: 100
        running: player.selfCheck
        repeat: true
        onTriggered: {
            if (!player.hasSession || player.title === "" || queueRows.count === 0)
                return;
            console.log("check " + JSON.stringify({
                window: window.title,
                device: deviceBox.currentText,
                title: titleHeading.text,
                transcode: transcodeLabel.text,
                position: positionLabel.text,
                duration: durationLabel.text,
                play: playButton.text,
                stopEnabled: stopButton.enabled,
                subtitle: subtitlesBox.currentText,
                subtitleCount: subtitlesBox.count,
                queue: queueHeading.text,
                queueRows: queueRows.count
            }));
            Qt.quit();
        }
    }

    Timer {
        interval: 1000
        running: player.hasSession
        repeat: true
        onTriggered: player.tick()
    }

    pageStack.initialPage: Kirigami.ScrollablePage {
        id: page

        padding: Kirigami.Units.largeSpacing

        header: QQC2.ToolBar {
            visible: player.devices.length > 0
            contentItem: RowLayout {
                spacing: Kirigami.Units.smallSpacing

                QQC2.Label {
                    id: deviceLabel
                    text: player.tr("Device")
                }
                QQC2.ComboBox {
                    id: deviceBox
                    displayText: deviceBoxText.elidedText
                    ElidedText {
                        id: deviceBoxText
                        box: deviceBox
                    }
                    // A long device name must not push Configure… out of the window.
                    Layout.fillWidth: true
                    Layout.preferredWidth: Kirigami.Units.gridUnit * 10
                    Layout.maximumWidth: Kirigami.Units.gridUnit * 16
                    model: player.devices
                    currentIndex: player.deviceIndex
                    Accessible.name: deviceLabel.text
                    onActivated: index => player.chooseDevice(index)
                    delegate: PlainItem {
                        box: deviceBox
                    }
                }
                Item {
                    Layout.fillWidth: true
                }
                QQC2.Button {
                    id: configureButton
                    text: player.tr("Configure…")
                    icon.name: "configure"
                    onClicked: player.configure()
                }
            }
        }

        ColumnLayout {
            spacing: Kirigami.Units.largeSpacing

            // The error banner. Not Kirigami.InlineMessage: its label reads markup (AutoText), and the error has device
            // names and titles from the network (B3).
            QQC2.Frame {
                id: errorBanner
                Layout.fillWidth: true
                visible: player.error !== ""
                background: Rectangle {
                    color: Kirigami.Theme.negativeBackgroundColor
                    border.color: Kirigami.Theme.negativeTextColor
                    radius: Kirigami.Units.cornerRadius
                }
                contentItem: RowLayout {
                    spacing: Kirigami.Units.smallSpacing
                    Kirigami.Icon {
                        source: "dialog-error"
                        Layout.preferredWidth: Kirigami.Units.iconSizes.smallMedium
                        Layout.preferredHeight: Kirigami.Units.iconSizes.smallMedium
                    }
                    QQC2.Label {
                        id: errorText
                        Layout.fillWidth: true
                        text: player.error
                        textFormat: Text.PlainText
                        wrapMode: Text.Wrap
                    }
                    QQC2.Button {
                        visible: player.errorFfmpeg
                        text: player.tr("How to install ffmpeg")
                        onClicked: {
                            ffmpegDialog.open();
                            player.dismissError();
                        }
                    }
                    QQC2.Button {
                        visible: player.errorOpenPort
                        text: player.tr("Open port…")
                        onClicked: {
                            player.showFirewall();
                            player.dismissError();
                        }
                    }
                    QQC2.ToolButton {
                        icon.name: "dialog-close"
                        display: QQC2.AbstractButton.IconOnly
                        text: player.tr("Close")
                        onClicked: player.dismissError()
                    }
                }
            }

            Kirigami.PlaceholderMessage {
                Layout.fillWidth: true
                Layout.topMargin: Kirigami.Units.gridUnit * 4
                visible: !player.hasSession
                icon.name: "video-display"
                text: player.message
                explanation: player.explanation
            }

            ColumnLayout {
                visible: player.hasSession
                Layout.fillWidth: true
                spacing: Kirigami.Units.largeSpacing

                // ponytail: no thumbnail. The daemon does not give one; the frame shows the type icon.
                Rectangle {
                    Layout.fillWidth: true
                    Layout.preferredHeight: Kirigami.Units.gridUnit * 9
                    color: Kirigami.Theme.alternateBackgroundColor
                    border.color: Kirigami.ColorUtils.linearInterpolation(Kirigami.Theme.backgroundColor, Kirigami.Theme.textColor, 0.2)
                    Kirigami.Icon {
                        anchors.centerIn: parent
                        width: Kirigami.Units.iconSizes.huge
                        height: width
                        source: "video-x-generic"
                    }
                }

                ColumnLayout {
                    Layout.fillWidth: true
                    spacing: 0
                    Kirigami.Heading {
                        id: titleHeading
                        Layout.fillWidth: true
                        level: 3
                        text: player.title
                        textFormat: Text.PlainText
                        elide: Text.ElideMiddle
                    }
                    QQC2.Label {
                        id: transcodeLabel
                        Layout.fillWidth: true
                        elide: Text.ElideRight
                        visible: player.transcode !== ""
                        text: player.transcode
                        opacity: 0.7
                    }
                }

                RowLayout {
                    QQC2.Label {
                        id: positionLabel
                        text: player.positionText
                    }
                    QQC2.Slider {
                        id: seek
                        Layout.fillWidth: true
                        from: 0
                        to: player.duration
                        enabled: player.canSeek
                        Accessible.name: player.tr("Position")
                        onMoved: seekWait.restart()
                        Timer {
                            id: seekWait
                            interval: window.settle
                            onTriggered: player.seek(seek.value)
                        }
                        Binding on value {
                            when: !seek.pressed && !seekWait.running
                            value: player.position
                            restoreMode: Binding.RestoreNone
                        }
                    }
                    QQC2.Label {
                        id: durationLabel
                        text: player.durationText
                    }
                }

                RowLayout {
                    spacing: Kirigami.Units.smallSpacing
                    // ponytail: with a style that the user sets (QT_QUICK_CONTROLS_STYLE, not org.kde.desktop), Previous,
                    // Next and Stop can show no icon and no text. Qt gives no style name to QML. Upgrade: a Rust property
                    // with QQuickStyle::name(), then TextOnly for other styles.
                    QQC2.Button {
                        icon.name: "media-skip-backward"
                        display: QQC2.AbstractButton.IconOnly
                        text: player.tr("Previous")
                        enabled: player.canPrevious
                        QQC2.ToolTip.text: text
                        QQC2.ToolTip.visible: hovered
                        onClicked: player.previous()
                    }
                    QQC2.Button {
                        id: playButton
                        icon.name: player.resume ? "media-playback-start" : "media-playback-pause"
                        text: player.resume ? player.tr("Resume") : player.tr("Pause")
                        enabled: player.canPlayPause
                        highlighted: true
                        onClicked: player.playPause()
                    }
                    QQC2.Button {
                        icon.name: "media-skip-forward"
                        display: QQC2.AbstractButton.IconOnly
                        text: player.tr("Next")
                        enabled: player.canNext
                        QQC2.ToolTip.text: text
                        QQC2.ToolTip.visible: hovered
                        onClicked: player.next()
                    }
                    QQC2.Button {
                        id: stopButton
                        icon.name: "media-playback-stop"
                        display: QQC2.AbstractButton.IconOnly
                        text: player.tr("Stop")
                        enabled: player.canStop
                        QQC2.ToolTip.text: text
                        QQC2.ToolTip.visible: hovered
                        onClicked: player.stop()
                    }
                    Item {
                        Layout.fillWidth: true
                    }
                    QQC2.Label {
                        id: volumeLabel
                        text: player.tr("Volume")
                    }
                    QQC2.Slider {
                        id: volume
                        Layout.preferredWidth: Kirigami.Units.gridUnit * 6
                        from: 0
                        to: 1
                        value: player.volume
                        enabled: player.canVolume
                        Accessible.name: volumeLabel.text
                        onMoved: volumeWait.restart()
                        Timer {
                            id: volumeWait
                            interval: window.settle
                            onTriggered: player.setLevel(volume.value)
                        }
                    }
                }

                RowLayout {
                    QQC2.Label {
                        id: subtitlesLabel
                        text: player.tr("Subtitles")
                    }
                    QQC2.ComboBox {
                        id: subtitlesBox
                        displayText: subtitlesBoxText.elidedText
                        ElidedText {
                            id: subtitlesBoxText
                            box: subtitlesBox
                        }
                        // A long track label must not widen the window.
                        Layout.fillWidth: true
                        Layout.preferredWidth: Kirigami.Units.gridUnit * 10
                        Layout.maximumWidth: Kirigami.Units.gridUnit * 16
                        model: player.subtitles
                        currentIndex: player.subtitleIndex
                        enabled: player.canSubtitles
                        Accessible.name: subtitlesLabel.text
                        onActivated: index => player.chooseSubtitle(index)
                        delegate: PlainItem {
                            box: subtitlesBox
                        }
                    }
                }

                Kirigami.Heading {
                    id: queueHeading
                    level: 4
                    text: player.tr("Queue · {n}").replace("{n}", player.queue.length)
                }
                Repeater {
                    id: queueRows
                    model: player.queue
                    delegate: QQC2.ItemDelegate {
                        id: row
                        required property string modelData
                        required property int index
                        readonly property bool playing: index === player.queueCurrent
                        Layout.fillWidth: true
                        highlighted: playing
                        // No `text`: the delegate shows it as a tool tip that reads markup.
                        Accessible.name: modelData
                        Accessible.description: playing ? player.tr("Playing") : ""
                        contentItem: RowLayout {
                            Kirigami.Icon {
                                visible: row.playing
                                source: "media-playback-start"
                                Layout.preferredWidth: Kirigami.Units.iconSizes.small
                                Layout.preferredHeight: Kirigami.Units.iconSizes.small
                            }
                            QQC2.Label {
                                Layout.fillWidth: true
                                text: row.modelData
                                textFormat: Text.PlainText
                                elide: Text.ElideMiddle
                            }
                        }
                    }
                }
            }
        }
    }

    // REQ-L10N-010: the first focus goes to the device combo box at the top, as in the GTK window.
    Connections {
        target: player
        function onDevicesChanged() {
            if (player.devices.length > 0 && !window.focused) {
                // Tab focus: the focus ring shows, as after a Tab key.
                deviceBox.forceActiveFocus(Qt.TabFocusReason);
                window.focused = true;
            }
        }
    }
    // The first focus is set once: a later list change does not move it.
    property bool focused: false
    Component.onCompleted: player.start()
}
