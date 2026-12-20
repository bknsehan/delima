fn main() {
    for library in [
        "gstreamer-1.0",
        "gstreamer-app-1.0",
        "gstreamer-video-1.0",
        "gstreamer-allocators-1.0",
    ] {
        pkg_config::Config::new()
            .atleast_version("1.24")
            .probe(library)
            .unwrap_or_else(|error| panic!("pkg-config {library}: {error}"));
    }
    println!("cargo:rerun-if-changed=build.rs");
}
