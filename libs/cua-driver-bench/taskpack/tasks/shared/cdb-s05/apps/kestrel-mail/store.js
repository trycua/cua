"use strict";

const fs = require("fs");
const path = require("path");

const FIELDS = ["id", "from", "date", "subject", "body"];

function validMessage(message) {
  return Boolean(message) && typeof message === "object" && !Array.isArray(message) &&
    FIELDS.every(function (field) { return typeof message[field] === "string" && message[field] !== ""; });
}

// A read-only inbox: messages.json is loaded, validated and never written.
class MailStore {
  constructor(workspace) {
    this.file = path.join(path.resolve(workspace), "mail", "messages.json");
  }

  list() {
    const document = JSON.parse(fs.readFileSync(this.file, "utf8"));
    if (!document || !Array.isArray(document.messages)) {
      throw new Error("mail store needs a messages array");
    }
    const ids = new Set();
    document.messages.forEach(function (message) {
      if (!validMessage(message)) throw new Error("malformed mail message");
      if (ids.has(message.id)) throw new Error("duplicate mail message id: " + message.id);
      ids.add(message.id);
    });
    return document.messages
      .map(function (message) { return Object.freeze(Object.assign({}, message)); })
      .sort(function (a, b) { return a.date < b.date ? 1 : a.date > b.date ? -1 : 0; });
  }
}

module.exports = { MailStore, validMessage };
