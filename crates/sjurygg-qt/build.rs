use cxx_qt_build::{CxxQtBuilder, QmlModule};
use std::error::Error;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn Error>> {
    CxxQtBuilder::new_qml_module(
        QmlModule::new("io.github.wireless_cable.Sjurygg").qml_files([
            "qml/Main.qml",
            "qml/PrefsWindow.qml",
            "qml/QueueWindow.qml",
        ]),
    )
    .files(["src/bridge.rs"])
    .qrc("qtquickcontrols2.qrc")
    .build();
    strip_opaque_types()
}

// qt-build-utils runs qmltyperegistrar without --foreign-types. Since Qt 6.12, qmltyperegistrar then writes
// opaque placeholder components for QString, QStringList, bool and double into plugin.qmltypes. These hide the
// builtin types from qmllint: "Member "length" not found on type "QStringList"". The placeholders are for tools
// only, so remove them from the exported plugin.qmltypes that qmllint reads.
// ponytail: remove this function when qt-build-utils gives --foreign-types to qmltyperegistrar.
fn strip_opaque_types() -> Result<(), Box<dyn Error>> {
    let module = "qml_modules/io/github/wireless_cable/Sjurygg/plugin.qmltypes";
    let export = std::env::var_os("CXX_QT_EXPORT_DIR").map(|dir| PathBuf::from(dir).join(module));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR is not set")?);
    let path = export
        .into_iter()
        .chain(out.ancestors().map(|dir| dir.join("cxxqt").join(module)))
        .find(|path| path.exists())
        .ok_or("cxx-qt-build did not export plugin.qmltypes")?;
    let text = std::fs::read_to_string(&path)?;
    let kept: String = text
        .lines()
        .filter(|line| !line.contains("isTypeOpaque: true"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&path, kept)?;
    Ok(())
}
