fn main() {
    // rust-i18n reads `locales/` at compile time without telling cargo.
    println!("cargo:rerun-if-changed=locales");
    // Explorer, the taskbar and the installer's shortcuts take the icon from the exe.
    println!("cargo:rerun-if-changed=assets/AppIcon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile_for(
            "packaging/windows/lumireel.rc",
            ["lumireel"],
            embed_resource::ParamsIncludeDirs(["assets"]),
        )
        .manifest_optional()
        .unwrap();
    }
}
