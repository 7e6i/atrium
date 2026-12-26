//! Atrium GUI Tauri shell (Linux desktop).
//!
//! Loads the local zero-trust client UI at http://127.0.0.1:7360
//! (run `atrium client run`).

pub fn run() {
    tauri::Builder::default()
        .run(tauri::generate_context!())
        .expect("error while running Atrium GUI");
}
