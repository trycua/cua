"""Synthetic GTK entries: independent receiver-state oracle, no host desktop."""
import gi, json, os, sys, time
from pathlib import Path
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk, Gdk
name, out = sys.argv[1:]
out = Path(out)
def emit(kind, **kw):
    with (out/'receiver.jsonl').open('a') as f:
        f.write(json.dumps(dict(t=time.monotonic_ns(), target=name, kind=kind, **kw))+'\n')
def activate(app):
    win = Gtk.ApplicationWindow(application=app, title='Transport-'+name)
    win.set_default_size(500, 250)
    entry = Gtk.Entry()
    win.set_child(entry)
    def changed(e):
        text = e.get_text()
        emit('changed', text=text)
        tmp = out/(name+'.state.tmp')
        tmp.write_text(json.dumps(dict(text=text, pid=os.getpid(), target=name, monotonic_ns=time.monotonic_ns())))
        tmp.replace(out/(name+'.state.json'))
    entry.connect('changed', changed)
    keys = Gtk.EventControllerKey()
    keys.connect('key-pressed', lambda c, kv, kc, st: emit('key-pressed', key=Gdk.keyval_name(kv), keyval=kv, keycode=kc, modifiers=int(st)) or False)
    keys.connect('key-released', lambda c, kv, kc, st: emit('key-released', key=Gdk.keyval_name(kv), keyval=kv, keycode=kc, modifiers=int(st)))
    keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
    win.add_controller(keys)
    changed(entry)
    win.present()
    entry.grab_focus()
app = Gtk.Application(application_id='ai.cua.transport.'+name)
app.connect('activate', activate)
app.run([])
