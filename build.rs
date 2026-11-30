fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_manifest_file("app.manifest");
        if let Err(err) = res.compile() {
            println!("cargo:warning=failed to embed app.manifest resource: {err}");
        }
    }
}
