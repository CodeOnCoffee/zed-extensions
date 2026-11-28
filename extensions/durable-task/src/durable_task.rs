use std::{env, fs};

use zed_extension_api::{self as zed, LanguageServerId, Result};

const SERVER_NAME: &str = "durable-task-language-server";
const RELEASE_REPOSITORY: &str = "CodeOnCoffee/zed-extensions";

struct DurableTaskExtension {
    cached_binary_path: Option<String>,
}

impl DurableTaskExtension {
    fn server_binary_path(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<String> {
        if let Some(path) = worktree.which(SERVER_NAME) {
            return Ok(path);
        }

        if let Some(path) = &self.cached_binary_path
            && fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
        {
            return Ok(path.clone());
        }

        zed::set_language_server_installation_status(
            language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );
        let release = zed::latest_github_release(
            RELEASE_REPOSITORY,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )?;

        let (operating_system, architecture) = zed::current_platform();
        let architecture = match architecture {
            zed::Architecture::Aarch64 => "aarch64",
            zed::Architecture::X86 => return Err("Durable Task requires a 64-bit platform".into()),
            zed::Architecture::X8664 => "x86_64",
        };
        let (operating_system, extension, archive_type) = match operating_system {
            zed::Os::Linux => (
                "unknown-linux-musl",
                "tar.gz",
                zed::DownloadedFileType::GzipTar,
            ),
            zed::Os::Mac => ("apple-darwin", "tar.gz", zed::DownloadedFileType::GzipTar),
            zed::Os::Windows => ("pc-windows-msvc", "zip", zed::DownloadedFileType::Zip),
        };
        let asset_name = format!("{SERVER_NAME}-{architecture}-{operating_system}.{extension}");
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| {
                format!(
                    "release {} has no asset named {asset_name}",
                    release.version
                )
            })?;

        let version_directory = format!("{SERVER_NAME}-{}", release.version);
        let executable_name = if operating_system == "pc-windows-msvc" {
            format!("{SERVER_NAME}.exe")
        } else {
            SERVER_NAME.to_string()
        };
        let binary_path = format!("{version_directory}/{executable_name}");

        if !fs::metadata(&binary_path).is_ok_and(|metadata| metadata.is_file()) {
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::Downloading,
            );
            fs::create_dir_all(&version_directory).map_err(|error| {
                format!("failed to create server directory {version_directory}: {error}")
            })?;
            zed::download_file(&asset.download_url, &version_directory, archive_type)
                .map_err(|error| format!("failed to download {asset_name}: {error}"))?;

            if operating_system != "pc-windows-msvc" {
                zed::make_file_executable(&binary_path)?;
            }
            zed::set_language_server_installation_status(
                language_server_id,
                &zed::LanguageServerInstallationStatus::None,
            );
        }

        let entries = fs::read_dir(".")
            .map_err(|error| format!("failed to list extension work directory: {error}"))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!("failed to read an extension work directory entry: {error}")
            })?;
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if file_name.starts_with(&format!("{SERVER_NAME}-"))
                && file_name.as_ref() != version_directory
                && let Err(error) = fs::remove_dir_all(entry.path())
            {
                eprintln!("failed to remove old Durable Task server {file_name}: {error}");
            }
        }

        self.cached_binary_path = Some(binary_path.clone());
        Ok(binary_path)
    }
}

impl zed::Extension for DurableTaskExtension {
    fn new() -> Self {
        Self {
            cached_binary_path: None,
        }
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let binary_path = self.server_binary_path(language_server_id, worktree)?;
        let binary_path = env::current_dir()
            .map_err(|error| format!("failed to resolve extension work directory: {error}"))?
            .join(binary_path)
            .to_string_lossy()
            .into_owned();

        Ok(zed::Command {
            command: binary_path,
            args: Vec::new(),
            env: Default::default(),
        })
    }
}

zed::register_extension!(DurableTaskExtension);
