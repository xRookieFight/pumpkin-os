fn main() {
    // glyphs get pre-rendered into the binary: there's no font loading on the target
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer)
        .with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/shell.slint", config).expect("slint build failed");
}
