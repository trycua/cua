"use strict";

const path = require("path");
const { app, BrowserWindow, ipcMain } = require("electron");
const { MailStore } = require("./store.js");

app.commandLine.appendSwitch("force-renderer-accessibility");

const NAME = "Kestrel Mail";

function flag(name) {
  const prefix = "--" + name + "=";
  const argument = process.argv.find(function (item) { return item.startsWith(prefix); });
  return argument ? argument.slice(prefix.length) : null;
}

const workspaceFlag = flag("workspace");
if (!workspaceFlag) {
  throw new Error("Kestrel Mail needs --workspace=<path>");
}

const workspace = path.resolve(workspaceFlag);
const store = new MailStore(workspace);

app.setName(NAME);
app.setPath("userData", path.join(workspace, ".runtime", "electron-mail"));

ipcMain.handle("mail:list", function () { return store.list(); });

function createWindow() {
  const window = new BrowserWindow({
    width: 900,
    height: 720,
    title: NAME,
    backgroundColor: "#f6f7fb",
    webPreferences: {
      preload: path.join(__dirname, "preload.js"),
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
      partition: "persist:kestrel-mail",
    },
  });
  window.setMenuBarVisibility(false);
  window.loadFile(path.join(__dirname, "renderer", "index.html"));
}

app.whenReady().then(createWindow);
app.on("window-all-closed", function () { app.quit(); });
