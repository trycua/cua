"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { MailStore } = require("../store.js");

const FIXTURE = path.join(__dirname, "..", "..", "..", "fixture", "mail", "messages.json");

function workspace(document) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "kestrel-mail-"));
  fs.mkdirSync(path.join(root, "mail"));
  fs.writeFileSync(path.join(root, "mail", "messages.json"), JSON.stringify(document));
  return root;
}

test("lists the fixture newest first without writing it", function () {
  const document = JSON.parse(fs.readFileSync(FIXTURE, "utf8"));
  const root = workspace(document);
  const file = path.join(root, "mail", "messages.json");
  const before = fs.readFileSync(file);
  const messages = new MailStore(root).list();
  assert.equal(messages.length, document.messages.length);
  for (let index = 1; index < messages.length; index += 1) {
    assert.ok(messages[index - 1].date >= messages[index].date);
  }
  assert.deepEqual(fs.readFileSync(file), before);
});

test("returned messages are frozen copies", function () {
  const root = workspace({ messages: [{ id: "m1", from: "a", date: "2026-11-01", subject: "s", body: "b" }] });
  const [message] = new MailStore(root).list();
  assert.throws(function () { message.body = "changed"; }, TypeError);
});

test("rejects malformed and duplicate messages", function () {
  assert.throws(function () { new MailStore(workspace({})).list(); }, /messages array/);
  assert.throws(function () {
    new MailStore(workspace({ messages: [{ id: "m1", from: "a", date: "d", subject: "s" }] })).list();
  }, /malformed/);
  const message = { id: "m1", from: "a", date: "d", subject: "s", body: "b" };
  assert.throws(function () {
    new MailStore(workspace({ messages: [message, message] })).list();
  }, /duplicate/);
});
