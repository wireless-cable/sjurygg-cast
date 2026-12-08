pragma ComponentBehavior: Bound

// The dialog of mockup 3 alone (REQ-CST-021, REQ-WEB-060): `sjurygg-qt --ask-queue`. The values and the calls are on
// `QueueDialog` (src/queue.rs). The window shows when the text is known, or an error.
import QtQuick
import QtQuick.Layouts
import QtQuick.Controls as QQC2
import org.kde.kirigami as Kirigami
import io.github.wireless_cable.Sjurygg

QQC2.ApplicationWindow {
    id: window

    title: "sjurygg"
    visible: dialog.ready || dialog.error !== ""
    width: Kirigami.Units.gridUnit * 24
    height: content.implicitHeight + Kirigami.Units.largeSpacing * 4
    minimumWidth: Kirigami.Units.gridUnit * 18
    minimumHeight: height
    flags: Qt.Dialog
    // The Kirigami colours of the labels also for the window: else a dark Qt palette gives dark text on dark.
    color: Kirigami.Theme.backgroundColor

    QueueDialog {
        id: dialog
        onFinished: Qt.quit()
        onReadyChanged: {
            if (ready)
                addButton.forceActiveFocus(Qt.TabFocusReason);
        }
        onErrorChanged: {
            if (error === "")
                return;
            closeButton.forceActiveFocus(Qt.TabFocusReason);
            // `--self-check`: print the error and end, as Close does.
            if (selfCheck) {
                console.log("check-error " + error);
                Qt.quit();
            }
        }
    }

    function send() {
        dialog.answer(true, replaceButton.checked, rememberBox.checked);
    }

    // Escape and the close of the window cast nothing (`cancel` for `--print-choice`).
    onClosing: dialog.error !== "" ? Qt.quit() : dialog.answer(false, false, false)

    // `--self-check`: print the values of the dialog, then press Send (Cancel with `--self-check-cancel`).
    Timer {
        interval: 100
        running: dialog.selfCheck && dialog.ready
        onTriggered: {
            console.log("check " + JSON.stringify({
                heading: heading.text,
                body: body.text,
                add: addButton.checked,
                remember: rememberBox.checked,
                send: sendButton.text,
                // The Tab order from the first choice.
                tabs: [addButton, addButton.nextItemInFocusChain(true), rememberBox.nextItemInFocusChain(true), sendButton.nextItemInFocusChain(true)].map(b => b.text)
            }));
            (dialog.selfCheckCancel ? cancelButton : sendButton).clicked();
        }
    }

    ColumnLayout {
        id: content
        anchors.fill: parent
        anchors.margins: Kirigami.Units.largeSpacing * 2
        spacing: Kirigami.Units.largeSpacing

        // Return sends also from a choice or the box. Cancel keeps its own Return.
        Keys.onReturnPressed: cancelButton.activeFocus ? dialog.answer(false, false, false) : window.send()
        Keys.onEnterPressed: cancelButton.activeFocus ? dialog.answer(false, false, false) : window.send()
        Keys.onEscapePressed: window.close()

        ColumnLayout {
            visible: dialog.error === ""
            spacing: Kirigami.Units.largeSpacing
            Layout.fillWidth: true

            Kirigami.Heading {
                id: heading
                Layout.fillWidth: true
                level: 3
                text: dialog.heading
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
            }
            QQC2.Label {
                id: body
                Layout.fillWidth: true
                text: dialog.body
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
            }
            QQC2.ButtonGroup {
                id: choice
            }
            // Mockup 3 selects "Add to the queue" and sets "Remember my choice" on.
            QQC2.RadioButton {
                id: addButton
                checked: true
                text: dialog.tr("Add to the queue")
                QQC2.ButtonGroup.group: choice
            }
            QQC2.RadioButton {
                id: replaceButton
                text: dialog.tr("Replace and play now")
                QQC2.ButtonGroup.group: choice
            }
            QQC2.CheckBox {
                id: rememberBox
                checked: true
                text: dialog.tr("Remember my choice")
            }
            QQC2.DialogButtonBox {
                Layout.fillWidth: true
                enabled: dialog.ready
                // Send first: the Tab order follows the KDE button order, Send then Cancel.
                QQC2.Button {
                    id: sendButton
                    text: dialog.tr("Send")
                    highlighted: true
                    QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.AcceptRole
                }
                QQC2.Button {
                    id: cancelButton
                    text: dialog.tr("Cancel")
                    QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.RejectRole
                }
                onAccepted: window.send()
                onRejected: dialog.answer(false, false, false)
            }
        }

        // An error of the daemon, the cast or the setting. Close ends the program.
        ColumnLayout {
            visible: dialog.error !== ""
            spacing: Kirigami.Units.largeSpacing
            Layout.fillWidth: true

            QQC2.Label {
                id: errorText
                Layout.fillWidth: true
                text: dialog.error
                textFormat: Text.PlainText
                wrapMode: Text.Wrap
            }
            QQC2.DialogButtonBox {
                Layout.fillWidth: true
                QQC2.Button {
                    id: closeButton
                    text: dialog.tr("Close")
                    QQC2.DialogButtonBox.buttonRole: QQC2.DialogButtonBox.RejectRole
                }
                onRejected: Qt.quit()
            }
        }
    }

    Component.onCompleted: dialog.start()
}
