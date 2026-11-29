fn main() {
    // Resource IDs match `app::Icons`. FileDescription "PeetConnect" is the name Windows puts
    // on the tray's notifications. Common Controls 6 for the accept prompt's task dialog.
    peet_winres::embed_with_icons_and_common_controls(
        "PeetConnect",
        &[
            (2, "tray-active.ico"),
            (3, "tray-paused.ico"),
            (4, "tray-offline.ico"),
        ],
    );
}
