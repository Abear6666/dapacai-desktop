fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(
            tauri_build::AppManifest::new().commands(&[
                "desktop_info",
                "detect_jianying_draft_root",
                "default_auto_save_dir",
                "pick_directory",
                "open_path",
                "reveal_in_folder",
                "save_single_file",
                "save_bytes_file",
                "import_jianying_draft",
                "import_asset_package",
                "batch_download_files",
                "resolve_local_media",
                "cache_remote_media",
            ]),
        ),
    )
    .expect("failed to run tauri-build");
}
