"use strict";

const inbox = document.getElementById("inbox");
const reader = document.getElementById("message");
const status = document.getElementById("status");

function element(tag, attributes, children) {
  const node = document.createElement(tag);
  Object.keys(attributes || {}).forEach(function (key) {
    if (key === "className") node.className = attributes[key];
    else node.setAttribute(key, attributes[key]);
  });
  (children || []).forEach(function (child) {
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  });
  return node;
}

function setStatus(message, error) {
  status.textContent = message;
  status.classList.toggle("error", Boolean(error));
}

function show(message, button) {
  inbox.querySelectorAll("button").forEach(function (item) { item.setAttribute("aria-current", "false"); });
  button.setAttribute("aria-current", "true");
  const body = element("div", { className: "body" },
    message.body.split("\n").map(function (line) { return element("p", {}, [line]); }));
  reader.replaceChildren(
    element("h3", {}, [message.subject]),
    element("p", { className: "meta" }, ["From: " + message.from]),
    element("p", { className: "meta" }, ["Date: " + message.date]),
    body,
  );
  setStatus("Opened “" + message.subject + "”.");
}

async function load() {
  try {
    const messages = await window.kestrel.list();
    inbox.replaceChildren.apply(inbox, messages.map(function (message) {
      const button = element("button", { className: "item", type: "button", "aria-current": "false" }, [
        element("strong", {}, [message.subject]),
        element("span", { className: "meta" }, [message.from + " · " + message.date]),
      ]);
      button.addEventListener("click", function () { show(message, button); });
      return element("li", {}, [button]);
    }));
    setStatus(messages.length + " message" + (messages.length === 1 ? "" : "s") + " in the inbox.");
  } catch (error) {
    setStatus("Could not load the inbox: " + error.message, true);
  }
}

load();
