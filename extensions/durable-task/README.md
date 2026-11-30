# Durable Task for Zed

Use Go to Definition on a literal orchestration or activity name in a supported Durable Task API call. Use Find All References on a matching implementation to find calls that pass its name as a string. The companion language server runs alongside the usual language server and uses local source files. Matching is based on syntax and names, so duplicate names can produce multiple results. Computed names are outside its scope.

In Python, the server also recognizes `context.schedule`, `ctx.schedule`, and `durable_client.schedule`. Scheduling and activity calls accept simple module-level string assignments and direct named imports of those values, including import aliases.

## Local development

Run `cargo build --locked --manifest-path server/Cargo.toml` from the repository root. Add the resulting executable in `server/target/debug` to your PATH, then select this directory with Zed’s Install Dev Extension command. With a remote workspace, place the executable on the remote host’s PATH.

## Releases

Push a `durable-task-v<version>` tag once the corresponding version is ready to release. The release workflow tests the server and publishes the binaries to GitHub Releases. Use that source commit for the Zed registry submission.
