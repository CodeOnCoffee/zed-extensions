# Durable Task for Visual Studio Code

Use **Go to Definition** on a supported orchestration or activity name in a Durable Task call. Use **Find All References** on the implementation to find callers. In Python, this includes supported calls that pass a module-level string constant or a directly imported constant. The extension runs alongside existing language extensions.

## Install

Download the `durable-task-<platform>.vsix` for your workspace host from a [GitHub release](https://github.com/CodeOnCoffee/zed-extensions/releases) that includes VS Code packages. Use **Extensions: Install from VSIX...** in VS Code. For Remote SSH, WSL, and Dev Containers, use the remote host’s platform and install from the remote window. The package includes the language server.

The server indexes the first workspace folder and any open supported source files. It matches statically known names. Dynamically computed names can’t be resolved.

## Build locally

Build the server with `cargo build --locked --release --manifest-path server/Cargo.toml` from the repository root. Copy its executable from `server/target/release` into `extensions/vscode/bin`, retaining the `.exe` suffix on Windows.

From `extensions/vscode`, run `npm ci` and `npm run package -- --target <platform>`. For example, use `win32-x64` for Windows x64 or `linux-x64` for Linux x64.
