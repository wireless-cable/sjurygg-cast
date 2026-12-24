pragma ComponentBehavior: Bound

// The preferences window of KDE Plasma (REQ-SET-001, mockup 8 part B): the groups Playback, Conversion, Devices and
// Network. The values and the calls are on `Prefs` (src/prefs.rs). Each change goes to the daemon at once. Only the
// signals of the user (activated, toggled, valueModified) send a value: a value from the daemon sends nothing.
import QtQuick
import QtQuick.Layouts
import QtQuick.Controls as QQC2
import org.kde.kirigami as Kirigami
import io.github.wireless_cable.Sjurygg

Kirigami.ApplicationWindow {
    id: window

    // A spin box sends its value this long after the last change: a press and hold of "+" sends one value.
    readonly property int settle: 300

    title: prefs.tr("Preferences")
    width: Kirigami.Units.gridUnit * 30
    height: Kirigami.Units.gridUnit * 36
    minimumWidth: Kirigami.Units.gridUnit * 22
    pageStack.globalToolBar.style: Kirigami.ApplicationHeaderStyle.None

    // `--self-check`: the name of a focus stop, its objectName or its text.
    function stopName(item) {
        return item.objectName || String(item.text ?? "");
    }

    function label(text) {
        return prefs.tr("{label}:").replace("{label}", prefs.tr(text));
    }

    // A spin box with the same number text in every language. `factor` 10: the value counts tenths.
    component NumberBox: QQC2.SpinBox {
        id: box
        property int factor: 1
        // The value when the user stops: after `settle`.
        signal settled(int value)
        editable: true
        Layout.minimumWidth: Kirigami.Units.gridUnit * 5
        textFromValue: value => prefs.decimalText(value / box.factor)
        valueFromText: text => Math.round(Number(text.replace(",", ".")) * box.factor)
        validator: RegularExpressionValidator {
            regularExpression: box.factor === 1 ? /[0-9]{1,5}/ : /[0-9]{1,4}([.,][0-9])?/
        }
        onValueModified: wait.restart()
        Timer {
            id: wait
            interval: window.settle
            onTriggered: box.settled(box.value)
        }
    }

    Prefs {
        id: prefs
        // The label of a passive notification reads markup (AutoText), and an error can hold text from the network
        // (B3). A word joiner after each "<" stops the markup and does not show.
        onNotice: text => window.showPassiveNotification(text.replace(/</g, "<\u2060"))
        onAdded: addField.clear()
        onRaiseWindow: {
            window.show();
            window.raise();
            window.requestActivate();
        }
    }

    // AddDevice cannot bring back the protocol, the pin and the name of a removed device: the user says yes first.
    // The name comes from the network (B3): the dialog has no title, and its labels are plain text.
    QQC2.Dialog {
        id: removeDialog
        // The device when the dialog opened. Not its row: an announce from the network can move the rows (B3).
        property string deviceId: ""
        property string deviceName: ""
        // The focus goes back to this button when the dialog closes.
        property Item opener: null
        function ask(index, button) {
            deviceId = prefs.deviceId(index);
            deviceName = prefs.deviceName(index);
            opener = button;
            open();
        }
        modal: true
        anchors.centerIn: parent
        width: Math.min(window.width - Kirigami.Units.gridUnit * 2, Kirigami.Units.gridUnit * 24)
        contentItem: ColumnLayout {
            spacing: Kirigami.Units.largeSpacing
            Kirigami.Heading {
                id: removeHeading
                Layout.fillWidth: true
                level: 3
                text: prefs.tr("Remove {name}?").replace("{name}", removeDialog.deviceName)
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
            }
            QQC2.Label {
                Layout.fillWidth: true
                text: prefs.tr("To cast to it again, add it again by its address. If you added it from a link or QR code, add it again from the link or QR code.")
                wrapMode: Text.Wrap
            }
        }
        footer: QQC2.DialogButtonBox {
            QQC2.Button {
                id: removeCancel
                text: prefs.tr("Cancel")
                QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.RejectRole
            }
            QQC2.Button {
                id: removeConfirm
                text: prefs.tr("Remove")
                icon.name: "edit-delete-remove"
                QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.DestructiveRole
                onClicked: {
                    prefs.removeDevice(removeDialog.deviceId);
                    removeDialog.close();
                }
            }
        }
        // Cancel is the default: the focus goes to it.
        onOpened: removeCancel.forceActiveFocus(Qt.TabFocusReason)
        onClosed: {
            if (opener)
                opener.forceActiveFocus(Qt.TabFocusReason);
        }
    }

    // `--self-check`: when the devices show, print the values of the window, open the Remove dialog of the second
    // device, and change one value. The fake daemon then adds a device before it: confirm the dialog. End when the
    // fake daemon removed a device. With another second device, the daemon is not the fake one: change nothing, fail.
    // ".invalid" is a reserved name (RFC 2606): no real device has this address.
    Timer {
        property int step: 0
        interval: 100
        repeat: true
        running: prefs.selfCheck && prefs.ready && devices.count > 0
        onTriggered: {
            if (step === 1 && devices.count === 3) {
                step = 2;
                console.log("check-remove " + JSON.stringify(removeHeading.text));
                removeConfirm.clicked();
            } else if (step === 2 && devices.count === 2) {
                Qt.quit();
            }
            if (step !== 0)
                return;
            step = 1;
            if (prefs.deviceId(1) !== "manual:self-check.invalid" || prefs.deviceName(1) !== "Office") {
                console.log("check-failed: not the fake daemon");
                Qt.exit(1);
                return;
            }
            console.log("check " + JSON.stringify({
                window: window.title,
                openWindow: openWindowBox.checked,
                alreadyPlaying: alreadyPlayingBox.currentText,
                images: imagesBox.currentText,
                imageSeconds: imageSecondsBox.visible,
                imageTransition: transitionBox.currentText,
                transitionEnabled: transitionBox.enabled,
                gpu: gpuBox.currentText,
                burnIn: burnInBox.checked,
                port: portBox.displayText,
                devices: prefs.devices,
                subtitles: prefs.deviceSubtitles,
                banner: banner.visible
            }));
            // "Manually": the transition is off. The property alone sends nothing to the daemon.
            prefs.imagesManual = true;
            console.log("check-manual " + JSON.stringify({
                imageSeconds: imageSecondsBox.visible,
                transitionEnabled: transitionBox.enabled
            }));
            prefs.imagesManual = false;
            // The Tab order with the second device open: from the first control, each focus stop by its name.
            // itemAt() gives a QQuickItem: qmllint does not know the "open" property of the delegate.
            deviceRows.itemAt(1).open = true; // qmllint disable missing-property
            let tabs = [];
            let item = openWindowBox;
            for (let i = 0; i < 16; i++) {
                tabs.push(window.stopName(item));
                item = item.nextItemInFocusChain(true);
            }
            console.log("check-tabs " + JSON.stringify(tabs));
            removeDialog.ask(1, null);
            // A user change: the fake daemon gets SetSetting.
            openWindowBox.toggle();
            openWindowBox.toggled();
        }
    }
    // The self-check always ends, also with no daemon, no device or no list change.
    Timer {
        interval: 30000
        running: prefs.selfCheck
        onTriggered: {
            console.log("check-failed: no end in 30 s");
            Qt.exit(1);
        }
    }

    pageStack.initialPage: Kirigami.ScrollablePage {
        id: page

        // Our own text: the daemon does not answer.
        header: Kirigami.InlineMessage {
            id: banner
            position: Kirigami.InlineMessage.Position.Header
            type: Kirigami.MessageType.Error
            visible: prefs.down !== ""
            text: prefs.down
            actions: Kirigami.Action {
                text: prefs.tr("Try Again")
                icon.name: "view-refresh"
                onTriggered: prefs.retry()
            }
        }

        ColumnLayout {
            spacing: Kirigami.Units.largeSpacing
            enabled: prefs.ready

            Kirigami.FormLayout {
                id: settings
                Layout.fillWidth: true

                Kirigami.Separator {
                    Kirigami.FormData.isSection: true
                    Kirigami.FormData.label: prefs.tr("Playback")
                }
                QQC2.CheckBox {
                    id: openWindowBox
                    text: prefs.tr("Open player window when casting")
                    checked: prefs.openWindow
                    onToggled: prefs.changeOpenWindow(checked)
                }
                QQC2.ComboBox {
                    id: alreadyPlayingBox
                    objectName: "alreadyPlayingBox"
                    Kirigami.FormData.label: window.label("TV already playing")
                    Accessible.name: prefs.tr("TV already playing")
                    model: [prefs.tr("Ask"), prefs.tr("Add to queue"), prefs.tr("Replace")]
                    currentIndex: prefs.alreadyPlaying
                    onActivated: index => prefs.changeAlreadyPlaying(index)
                }
                QQC2.ComboBox {
                    id: imagesBox
                    objectName: "imagesBox"
                    Kirigami.FormData.label: window.label("Images advance")
                    Accessible.name: prefs.tr("Images advance")
                    model: [prefs.tr("Manually"), prefs.tr("After some seconds")]
                    currentIndex: prefs.imagesManual ? 0 : 1
                    onActivated: index => prefs.changeImages(index === 0, imageSecondsBox.value)
                }
                NumberBox {
                    id: imageSecondsBox
                    Kirigami.FormData.label: window.label("Seconds per image")
                    visible: !prefs.imagesManual
                    from: 1
                    to: prefs.imageSecondsMax
                    value: prefs.imageSeconds
                    Accessible.name: prefs.tr("Seconds per image")
                    onSettled: value => prefs.changeImages(false, value)
                }
                QQC2.ComboBox {
                    id: transitionBox
                    objectName: "transitionBox"
                    Kirigami.FormData.label: window.label("Transition between images")
                    Accessible.name: prefs.tr("Transition between images")
                    // "Manually" has no transition (REQ-SET-004).
                    enabled: !prefs.imagesManual
                    model: [prefs.tr("None"), prefs.tr("Fade"), prefs.tr("Fade through black"), prefs.tr("Slide"), prefs.tr("Wipe")]
                    currentIndex: prefs.imageTransition
                    onActivated: index => prefs.changeImageTransition(index)
                }

                Kirigami.Separator {
                    Kirigami.FormData.isSection: true
                    Kirigami.FormData.label: prefs.tr("Conversion")
                }
                QQC2.ComboBox {
                    id: gpuBox
                    objectName: "gpuBox"
                    Kirigami.FormData.label: window.label("Use GPU")
                    Accessible.name: prefs.tr("Use GPU")
                    model: [prefs.tr("Automatic"), prefs.tr("CPU only")]
                    currentIndex: prefs.cpuOnly ? 1 : 0
                    onActivated: index => prefs.changeGpu(index === 1)
                }
                QQC2.CheckBox {
                    id: burnInBox
                    text: prefs.tr("Burn in picture subtitles")
                    checked: prefs.burnIn
                    onToggled: prefs.changeBurnIn(checked)
                }

                Kirigami.Separator {
                    Kirigami.FormData.isSection: true
                    Kirigami.FormData.label: prefs.tr("Devices")
                }
            }

            // The devices use the full width (mockup 8): outside the form, so that a long name or an open row does
            // not move its label column.
            // Each device: its name, its limit (REQ-MED-013), and Remove for a manual device. A click shows the
            // limit controls.
            ColumnLayout {
                id: devices
                readonly property int count: deviceRows.count
                Layout.fillWidth: true
                Layout.maximumWidth: Kirigami.Units.gridUnit * 30
                Layout.alignment: Qt.AlignHCenter
                spacing: 0
                Repeater {
                    id: deviceRows
                    model: prefs.devices
                    delegate: ColumnLayout {
                        id: device
                        required property string modelData
                        required property int index
                        property bool open: false
                        Layout.fillWidth: true
                        spacing: 0
                        QQC2.ItemDelegate {
                            id: deviceRow
                            objectName: "device " + device.index
                            Layout.fillWidth: true
                            // A Tab stop (REQ-L10N-010): Space, Return or Enter opens the row, and Tab goes on into
                            // its controls.
                            focusPolicy: Qt.StrongFocus
                            Keys.onReturnPressed: clicked()
                            Keys.onEnterPressed: clicked()
                            // No `text`: the delegate shows it as a tool tip that reads markup (B3).
                            Accessible.name: device.modelData
                            Accessible.description: prefs.deviceSubtitles[device.index] ?? ""
                            onClicked: device.open = !device.open
                            contentItem: RowLayout {
                                ColumnLayout {
                                    Layout.fillWidth: true
                                    spacing: 0
                                    // A long name is cut, and does not widen the page.
                                    QQC2.Label {
                                        Layout.fillWidth: true
                                        Layout.preferredWidth: 0
                                        text: device.modelData
                                        textFormat: Text.PlainText
                                        elide: Text.ElideRight
                                    }
                                    QQC2.Label {
                                        Layout.fillWidth: true
                                        Layout.preferredWidth: 0
                                        text: prefs.deviceSubtitles[device.index] ?? ""
                                        textFormat: Text.PlainText
                                        elide: Text.ElideRight
                                        opacity: 0.7
                                    }
                                }
                                Kirigami.Icon {
                                    source: device.open ? "arrow-up" : "arrow-down"
                                    Layout.preferredWidth: Kirigami.Units.iconSizes.small
                                    Layout.preferredHeight: Kirigami.Units.iconSizes.small
                                }
                            }
                        }
                        GridLayout {
                            visible: device.open
                            Layout.fillWidth: true
                            Layout.leftMargin: Kirigami.Units.gridUnit
                            Layout.bottomMargin: Kirigami.Units.largeSpacing
                            columns: 2
                            QQC2.Label {
                                id: heightLabel
                                text: window.label("Maximum resolution")
                            }
                            QQC2.ComboBox {
                                objectName: "height " + device.index
                                model: prefs.deviceHeights(device.index)
                                currentIndex: prefs.deviceHeight(device.index)
                                Accessible.name: prefs.tr("Maximum resolution")
                                onActivated: at => prefs.changeHeight(device.index, at)
                            }
                            QQC2.Label {
                                text: window.label("Maximum bit rate")
                            }
                            RowLayout {
                                NumberBox {
                                    factor: 10
                                    from: 0
                                    to: prefs.bitrateMax
                                    stepSize: 1
                                    value: prefs.deviceBitrate(device.index)
                                    Accessible.name: prefs.tr("Maximum bit rate")
                                    Accessible.description: prefs.tr("Mbit/s, 0 is no limit")
                                    onSettled: value => prefs.changeBitrate(device.index, value)
                                }
                                QQC2.Label {
                                    text: prefs.tr("Mbit/s, 0 is no limit")
                                    opacity: 0.7
                                }
                            }
                            QQC2.Button {
                                id: removeButton
                                Layout.columnSpan: 2
                                visible: prefs.deviceManual(device.index)
                                text: prefs.tr("Remove this device")
                                icon.name: "edit-delete-remove"
                                onClicked: removeDialog.ask(device.index, removeButton)
                            }
                        }
                    }
                }
            }
            RowLayout {
                Layout.fillWidth: true
                Layout.maximumWidth: Kirigami.Units.gridUnit * 30
                Layout.alignment: Qt.AlignHCenter
                QQC2.TextField {
                    id: addField
                    objectName: "addField"
                    Layout.fillWidth: true
                    placeholderText: prefs.tr("Add device by address or QR…")
                    Accessible.name: placeholderText
                    onAccepted: prefs.addDevice(text)
                }
                QQC2.Button {
                    text: prefs.tr("Add")
                    icon.name: "list-add"
                    enabled: addField.text.trim() !== ""
                    onClicked: prefs.addDevice(addField.text)
                }
            }

            Kirigami.FormLayout {
                id: network
                Layout.fillWidth: true
                twinFormLayouts: [settings]

                Kirigami.Separator {
                    Kirigami.FormData.isSection: true
                    Kirigami.FormData.label: prefs.tr("Network")
                }
                NumberBox {
                    id: portBox
                    Kirigami.FormData.label: window.label("Streaming port")
                    from: prefs.portMin
                    to: 65535
                    value: prefs.port
                    Accessible.name: prefs.tr("Streaming port")
                    Accessible.description: portNote.text
                    onSettled: value => prefs.changePort(value)
                }
                QQC2.Label {
                    id: portNote
                    Layout.fillWidth: true
                    Layout.maximumWidth: Kirigami.Units.gridUnit * 22
                    text: prefs.tr("The sjurygg service uses a new port after its next start.")
                    wrapMode: Text.Wrap
                    opacity: 0.7
                }
            }
        }
    }

    // REQ-L10N-010: the first focus goes to the first value when the daemon answers.
    Connections {
        target: prefs
        function onReadyChanged() {
            if (prefs.ready && !window.focused) {
                openWindowBox.forceActiveFocus(Qt.TabFocusReason);
                window.focused = true;
            }
        }
    }
    property bool focused: false
    Component.onCompleted: prefs.start()
}
