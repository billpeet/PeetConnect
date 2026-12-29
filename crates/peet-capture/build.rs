//! Compiles the PipeWire consumer on Linux.

fn main() {
    println!("cargo:rerun-if-changed=src/linux/pipewire.c");
    #[cfg(target_os = "linux")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let pipewire = pkg_config::Config::new()
            .atleast_version("0.3.60")
            .probe("libpipewire-0.3")
            .expect(
                "PipeWire's development files (Arch: libpipewire, Debian: libpipewire-0.3-dev)",
            );
        cc::Build::new()
            .file("src/linux/pipewire.c")
            // PipeWire's own headers are not warning-free.
            .flags(
                pipewire
                    .include_paths
                    .iter()
                    .map(|p| format!("-isystem{}", p.display())),
            )
            .define("_REENTRANT", None)
            .std("gnu11")
            .warnings(true)
            .extra_warnings(true)
            .compile("peet_pipewire");
    }
}
