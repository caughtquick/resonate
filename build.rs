fn main() {
    let config =
        cquifw::build_helper::with_cquifw_library(slint_build::CompilerConfiguration::new());
    slint_build::compile_with_config("ui/main.slint", config).expect("Slint build failed");
}
