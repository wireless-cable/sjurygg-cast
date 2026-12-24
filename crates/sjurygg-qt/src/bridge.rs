//! The cxx-qt bridge of the QML objects: `Player` (`qml/Main.qml`, code in `player.rs`), `Prefs` (`qml/PrefsWindow.qml`,
//! `prefs.rs`) and `QueueDialog` (`qml/QueueWindow.qml`, `queue.rs`).

pub use crate::player::PlayerRust;
pub use crate::prefs::PrefsRust;
pub use crate::queue::QueueRust;

#[cxx_qt::bridge]
pub mod qobject {
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
        include!("cxx-qt-lib/qstringlist.h");
        type QStringList = cxx_qt_lib::QStringList;
    }

    #[auto_cxx_name]
    extern "RustQt" {
        #[qobject]
        #[qml_element]
        // The device names of the sessions, and the shown one.
        #[qproperty(QStringList, devices)]
        #[qproperty(i32, device_index)]
        // True when a session shows; else `message` tells why not.
        #[qproperty(bool, has_session)]
        #[qproperty(QString, message)]
        #[qproperty(QString, explanation)]
        #[qproperty(QString, title)]
        #[qproperty(QString, transcode)]
        #[qproperty(f64, position)]
        #[qproperty(f64, duration)]
        #[qproperty(QString, position_text)]
        #[qproperty(QString, duration_text)]
        #[qproperty(f64, volume)]
        // The play button shows "Resume" (true) or "Pause".
        #[qproperty(bool, resume)]
        #[qproperty(bool, can_play_pause)]
        #[qproperty(bool, can_previous)]
        #[qproperty(bool, can_next)]
        #[qproperty(bool, can_stop)]
        #[qproperty(bool, can_seek)]
        #[qproperty(bool, can_volume)]
        #[qproperty(bool, can_subtitles)]
        #[qproperty(QStringList, subtitles)]
        #[qproperty(i32, subtitle_index)]
        #[qproperty(QStringList, queue)]
        #[qproperty(i32, queue_current)]
        // `--self-check` (the `it` test): the window prints its shown values and ends.
        #[qproperty(bool, self_check)]
        // The error has the action "How to install ffmpeg" (REQ-UI-030), not only Close.
        #[qproperty(bool, error_ffmpeg)]
        // The error has the action "Open port…" (REQ-NET-011): the dialog of the last `FetchBlocked`.
        #[qproperty(bool, error_open_port)]
        // The text of that dialog above the commands, and the commands. The zone comes from the daemon.
        #[qproperty(QString, firewall_why)]
        #[qproperty(QString, firewall_commands)]
        // The dialog has the button "Open Port" (REQ-NET-010): the daemon sent a firewalld zone.
        #[qproperty(bool, can_open_port)]
        // The last error for the user; empty when there is none.
        #[qproperty(QString, error)]
        type Player = super::PlayerRust;

        /// Connects to the daemon and follows its sessions. It shows the device of the command line first.
        #[qinvokable]
        fn start(self: Pin<&mut Self>);

        /// Shows the device of a later start (the second instance).
        #[qinvokable]
        fn want(self: Pin<&mut Self>, device: &QString);

        #[qinvokable]
        fn choose_device(self: Pin<&mut Self>, index: i32);

        #[qinvokable]
        fn play_pause(self: Pin<&mut Self>);

        #[qinvokable]
        fn previous(self: Pin<&mut Self>);

        #[qinvokable]
        fn next(self: Pin<&mut Self>);

        #[qinvokable]
        fn stop(self: Pin<&mut Self>);

        #[qinvokable]
        fn seek(self: Pin<&mut Self>, seconds: f64);

        #[qinvokable]
        fn set_level(self: Pin<&mut Self>, level: f64);

        #[qinvokable]
        fn choose_subtitle(self: Pin<&mut Self>, index: i32);

        /// Once each second from a QML timer: the local position count between two status updates.
        #[qinvokable]
        fn tick(self: Pin<&mut Self>);

        #[qinvokable]
        fn dismiss_error(self: Pin<&mut Self>);

        /// A later start asks to see this window (single instance).
        #[qsignal]
        fn raise_window(self: Pin<&mut Self>);

        /// The text of the dialog "Install ffmpeg": why, the commands and where the details are.
        #[qinvokable]
        fn ffmpeg_help(self: &Self) -> QString;

        /// "Open port…": the dialog gets the values of the last `FetchBlocked` and opens (`firewall_open`).
        #[qinvokable]
        fn show_firewall(self: Pin<&mut Self>);

        #[qsignal]
        fn firewall_open(self: Pin<&mut Self>);

        /// The session of the dialog no longer shows.
        #[qsignal]
        fn firewall_close(self: Pin<&mut Self>);

        /// `Session1.OpenFirewallPort` of the session that the dialog showed, with its own limit of 2 minutes.
        #[qinvokable]
        fn open_firewall_port(self: Pin<&mut Self>);

        /// Opens the preferences window.
        #[qinvokable]
        fn configure(self: Pin<&mut Self>);

        /// The translation of `text` (gettext domain `sjurygg`), for the fixed texts of the QML file.
        #[qinvokable]
        fn tr(self: &Self, text: &QString) -> QString;
    }

    impl cxx_qt::Threading for Player {}

    #[auto_cxx_name]
    extern "RustQt" {
        #[qobject]
        #[qml_element]
        // The daemon answered: the values can change.
        #[qproperty(bool, ready)]
        // The text of the banner when the daemon does not answer; empty when it answers.
        #[qproperty(QString, down)]
        #[qproperty(bool, open_window)]
        // An index into "Ask", "Add to queue" and "Replace".
        #[qproperty(i32, already_playing)]
        #[qproperty(bool, images_manual)]
        #[qproperty(i32, image_seconds)]
        // An index into the five transitions, "None" first.
        #[qproperty(i32, image_transition)]
        #[qproperty(bool, cpu_only)]
        #[qproperty(bool, burn_in)]
        #[qproperty(i32, port)]
        // The ranges of the spin boxes. The bit rate counts tenths of Mbit/s.
        #[qproperty(i32, port_min)]
        #[qproperty(i32, image_seconds_max)]
        #[qproperty(i32, bitrate_max)]
        // The device names (network text, B3) and their second lines: the address of a manual device, the limit.
        #[qproperty(QStringList, devices)]
        #[qproperty(QStringList, device_subtitles)]
        // `--self-check` (the `it` test): the window prints its shown values and ends.
        #[qproperty(bool, self_check)]
        type Prefs = super::PrefsRust;

        /// Connects to the daemon and shows its values.
        #[qinvokable]
        fn start(self: Pin<&mut Self>);

        /// "Try Again" of the banner.
        #[qinvokable]
        fn retry(self: Pin<&mut Self>);

        /// The resolution choices of device row `index`, its current choice, and its bit rate in tenths of Mbit/s.
        #[qinvokable]
        fn device_heights(self: &Self, index: i32) -> QStringList;
        #[qinvokable]
        fn device_height(self: &Self, index: i32) -> i32;
        #[qinvokable]
        fn device_bitrate(self: &Self, index: i32) -> i32;
        /// The device was added by its address: it has Remove.
        #[qinvokable]
        fn device_manual(self: &Self, index: i32) -> bool;
        #[qinvokable]
        fn device_name(self: &Self, index: i32) -> QString;
        #[qinvokable]
        fn device_id(self: &Self, index: i32) -> QString;

        #[qinvokable]
        fn change_height(self: Pin<&mut Self>, index: i32, at: i32);
        #[qinvokable]
        fn change_bitrate(self: Pin<&mut Self>, index: i32, tenths: i32);
        /// By its ID: the rows can move while the Remove dialog is open.
        #[qinvokable]
        fn remove_device(self: Pin<&mut Self>, id: &QString);
        #[qinvokable]
        fn add_device(self: Pin<&mut Self>, text: &QString);
        #[qinvokable]
        fn change_open_window(self: Pin<&mut Self>, on: bool);
        #[qinvokable]
        fn change_already_playing(self: Pin<&mut Self>, index: i32);
        #[qinvokable]
        fn change_images(self: Pin<&mut Self>, manual: bool, seconds: i32);
        #[qinvokable]
        fn change_image_transition(self: Pin<&mut Self>, index: i32);
        #[qinvokable]
        fn change_gpu(self: Pin<&mut Self>, cpu_only: bool);
        #[qinvokable]
        fn change_burn_in(self: Pin<&mut Self>, on: bool);
        #[qinvokable]
        fn change_port(self: Pin<&mut Self>, port: i32);

        /// The number text of a spin box: the same in every language.
        #[qinvokable]
        fn decimal_text(self: &Self, value: f64) -> QString;

        #[qinvokable]
        fn tr(self: &Self, text: &QString) -> QString;

        /// A short message for the user: a refused value, a failed call, "Device added".
        #[qsignal]
        fn notice(self: Pin<&mut Self>, text: QString);

        /// AddDevice succeeded: the field clears.
        #[qsignal]
        fn added(self: Pin<&mut Self>);

        /// A later start asks to see this window (single instance).
        #[qsignal]
        fn raise_window(self: Pin<&mut Self>);
    }

    impl cxx_qt::Threading for Prefs {}

    #[auto_cxx_name]
    extern "RustQt" {
        #[qobject]
        #[qml_element]
        // The text of mockup 3. The device name and the item are network text (B3).
        #[qproperty(QString, heading)]
        #[qproperty(QString, body)]
        // The text is known: the dialog shows and takes an answer.
        #[qproperty(bool, ready)]
        // An error for the user; empty when there is none.
        #[qproperty(QString, error)]
        #[qproperty(bool, self_check)]
        // `--self-check-cancel`: the self-check presses Cancel, not Send.
        #[qproperty(bool, self_check_cancel)]
        type QueueDialog = super::QueueRust;

        /// Connects to the daemon. A stored choice of `--print-choice` ends at once; else the text shows.
        #[qinvokable]
        fn start(self: Pin<&mut Self>);

        /// The answer of the user. `send` false: Cancel, Escape or the close of the window.
        #[qinvokable]
        fn answer(self: Pin<&mut Self>, send: bool, replace: bool, remember: bool);

        #[qinvokable]
        fn tr(self: &Self, text: &QString) -> QString;

        /// The program can end.
        #[qsignal]
        fn finished(self: Pin<&mut Self>);
    }

    impl cxx_qt::Threading for QueueDialog {}
}
