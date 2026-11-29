fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let mut build = cc::Build::new();
        build.file("src/picker_macos.m").flag("-fobjc-arc");
        if std::env::var_os("CARGO_FEATURE_TEST_FIXTURES").is_some() {
            build.define("ARCHIVE_TEST_FIXTURES", None);
        }
        build.compile("archive_file_picker");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rerun-if-changed=src/picker_macos.m");
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_edition((1, 19))
        .with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("compile the GUI");
}
