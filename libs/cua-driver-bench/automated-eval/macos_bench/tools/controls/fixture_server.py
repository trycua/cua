#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Tiny web fixture for the browser/Electron controls: a form page plus a witness. Every change the page makes is posted
back (`/set?key=value`) and written to STATE as {"fields": {...}} (the same shape BenchLab writes), so the arrangement
oracles can ask "did the action land in the intended window" without touching the page.

usage: fixture_server.py PORT STATE_JSON  (0 picks a free port; prints the listening port)
"""

import json
import os
import socketserver
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

PAGE = """<!doctype html><html><head><meta charset=utf-8><title>Fixture</title>
<style>body{font:15px sans-serif;margin:24px}label,select,textarea,button{display:block;margin:14px 0}
input[type=text]{width:260px;padding:6px}textarea{width:360px;height:120px}</style></head><body>
<h2>Order form</h2>
<label>Customer name <input id=n type=text aria-label="Customer name" autocomplete=off></label>
<label><input id=c type=checkbox> Notify me</label>
<label>Category <select id=cat aria-label="Category"><option value="">-</option><option>Hardware</option>
<option>Software</option><option>Training</option><option>Travel</option></select></label>
<label>Notes <textarea id=t aria-label="Notes">%s</textarea></label>
<label>Comment <textarea id=tc aria-label="Comment"></textarea></label>
<label>Rich <div id=ce contenteditable=true role=textbox aria-label="Rich" style="border:1px solid #888;width:360px;height:40px;padding:4px"></div></label>
<button id=b>Submit</button>
<script>
function set(k,v){fetch('/set?'+k+'='+encodeURIComponent(v)).catch(()=>{});}
document.getElementById('n').addEventListener('input',e=>set('customer_name',e.target.value));
document.getElementById('c').addEventListener('change',e=>set('notify',e.target.checked));
document.getElementById('cat').addEventListener('change',e=>set('category_title',e.target.value));
let last='';  // value poll: text inserted without an input event (an accessibility write) still reaches the witness
setInterval(()=>{const v=document.getElementById('n').value;if(v!==last){last=v;set('customer_name',v);}},150);
let lt='',lc='',ltc='';setInterval(()=>{const t=document.getElementById('t').value.split(String.fromCharCode(10)).filter(x=>!x.startsWith('line ')).join('|');if(t!==lt){lt=t;set('notes_extra',t);}
const tc=document.getElementById('tc').value;if(tc!==ltc){ltc=tc;set('comment',tc);}
const c=document.getElementById('ce').innerText;if(c!==lc){lc=c;set('rich',c);}set('hasfocus',document.hasFocus());},100);
document.addEventListener('focusin',e=>set('focus',e.target.id||e.target.tagName));
document.getElementById('b').addEventListener('click',()=>set('submitted',Date.now()));
</script></body></html>""" % ("\n".join(f"line {i}" for i in range(80)))

fields: dict = {
    "customer_name": "",
    "notify": False,
    "category_title": "",
    "rich": "",
    "notes_extra": "",
    "comment": "",
    "nav": "",
}
lock = threading.Lock()


def write_state() -> None:
    """Replace the state file whole: the oracles read it while the page posts."""
    tmp = sys.argv[2] + ".tmp"
    with open(tmp, "w") as handle:
        handle.write(json.dumps({"fields": fields}))
    os.replace(tmp, sys.argv[2])


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):  # noqa: D102
        pass

    def do_GET(self):  # noqa: N802
        u = urlparse(self.path)
        if u.path == "/set":
            with lock:
                for k, v in parse_qs(u.query).items():
                    fields[k] = (v[0] == "true") if k == "notify" else v[0]
                write_state()
            body = b"ok"
        else:
            if u.path.startswith(
                "/hit/"
            ):  # the URL-bar witness: the page the omnibox really navigated to
                with lock:
                    fields["nav"] = unquote(u.path[5:])
                    write_state()
            body = PAGE.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html" if u.path != "/set" else "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class FixtureServer(ThreadingHTTPServer):
    def server_bind(self) -> None:
        # Skip HTTPServer.server_bind's socket.getfqdn() call: reverse-DNS lookups on
        # 127.0.0.1 can stall before listen() on macOS, and BaseHTTPRequestHandler never uses server_name.
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = host.decode() if isinstance(host, (bytes, bytearray)) else host
        self.server_port = port


if __name__ == "__main__":
    write_state()
    # Browsers open spare connections and send nothing on them: one must not block the rest.
    with FixtureServer(("127.0.0.1", int(sys.argv[1])), H) as server:
        print(server.server_port, flush=True)
        server.serve_forever()
