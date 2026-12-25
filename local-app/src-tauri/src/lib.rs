//! Atrium GUI Tauri shell (desktop + Android).
//!
//! Desktop: loads the local zero-trust client UI at http://127.0.0.1:7360
//! (run `atrium client run`).
//! Android: runs the Atrium client core in-process inside the app and serves
//! the same UI/file API on 127.0.0.1:7360, starting with a small setup form.

#[cfg(target_os = "android")]
mod android;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.setup(|app| {
        android::start(app.handle().clone());
        Ok(())
    });
    builder
        .run(tauri::generate_context!())
        .expect("error while running Atrium GUI");
}
