const { constants } = require("node:fs");
const { access } = require("node:fs/promises");
const path = require("node:path");
const { pathToFileURL } = require("node:url");
const vscode = require("vscode");
const { LanguageClient, TransportKind } = require("vscode-languageclient/node");
const manifest = require("./package.json");

let client;

async function activate(context) {
  const executable = process.platform === "win32"
    ? "durable-task-language-server.exe"
    : "durable-task-language-server";
  const command = context.asAbsolutePath(path.join("bin", executable));
  try {
    await access(command, constants.X_OK);
  } catch (error) {
    vscode.window.showErrorMessage(
      `Durable Task could not launch its language server. Install the VSIX for ${process.platform}-${process.arch}. ${error.message}`,
    );
    return;
  }

  const documentSelector = manifest.activationEvents.map((event) => ({
    scheme: "file",
    language: event.slice("onLanguage:".length),
  }));
  client = new LanguageClient(
    "durable-task-language-server",
    "Durable Task",
    { command, transport: TransportKind.stdio },
    {
      documentSelector,
      uriConverters: {
        code2Protocol: (uri) => {
          if (uri.scheme !== "file") {
            return uri.toString();
          }
          // Match the drive-letter spelling used when the server indexes files on disk.
          const filePath = process.platform === "win32"
            ? uri.fsPath.replace(/^[a-z]:/i, (drive) => drive.toUpperCase())
            : uri.fsPath;
          return pathToFileURL(filePath).href;
        },
        protocol2Code: (uri) => vscode.Uri.parse(uri),
      },
    },
  );
  await client.start();
}

async function deactivate() {
  await client?.stop();
}

module.exports = { activate, deactivate };
