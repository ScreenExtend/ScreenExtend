fn main() {
    tauri_build::build();
    build_libsamplerate();
}

/// The best sinc converter from libsamplerate, linked statically. Always optimised: a debug build
/// running it at -O0 costs most of a core per stream.
fn build_libsamplerate() {
    let dir = std::path::Path::new("vendor/libsamplerate");
    println!("cargo:rerun-if-changed=vendor/libsamplerate");
    let mut b = cc::Build::new();
    b.include(dir)
        .include(dir.join("include"))
        .define("HAVE_CONFIG_H", None)
        .define("NDEBUG", None)
        .opt_level(3)
        .warnings(false);
    for f in ["samplerate.c", "src_sinc.c", "src_linear.c", "src_zoh.c"] {
        b.file(dir.join("src").join(f));
    }
    b.compile("samplerate");
}
