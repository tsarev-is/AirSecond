fn main() {
    let configuration = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("ui/translations");
    slint_build::compile_with_config("ui/main.slint", configuration).expect("compile the window");
}
