"use strict";

const { contextBridge, ipcRenderer } = require("electron");

contextBridge.exposeInMainWorld("kestrel", Object.freeze({
  list: function () { return ipcRenderer.invoke("mail:list"); },
}));
