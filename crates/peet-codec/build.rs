//! Compiles the FFmpeg shim on Linux.

fn main() {
    println!("cargo:rerun-if-changed=src/linux/ffmpeg.c");
    #[cfg(target_os = "linux")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let mut build = cc::Build::new();
        // FFmpeg 6.0 and later.
        for (library, version) in [
            ("libavcodec", "60"),
            ("libswscale", "7"),
            ("libavutil", "58"),
        ] {
            let found = pkg_config::Config::new()
                .atleast_version(version)
                .probe(library)
                .expect("FFmpeg's development files (Arch: ffmpeg, Debian: libavcodec-dev libswscale-dev)");
            build.includes(found.include_paths);
        }
        build
            .file("src/linux/ffmpeg.c")
            .std("gnu11")
            .warnings(true)
            .extra_warnings(true)
            .compile("peet_ffmpeg");
    }
}
