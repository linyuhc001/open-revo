fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "plugins_sample/slint/file-search-widget/widget.slint".to_string());
    let mut compiler = slint_interpreter::ComponentCompiler::default();
    let result = futures::executor::block_on(compiler.build_from_path(&path));
    match result {
        Some(_) => println!("{}: OK", path),
        None => {
            for diagnostic in compiler.diagnostics() {
                eprintln!("{:?}", diagnostic);
            }
            std::process::exit(1);
        }
    }
}
