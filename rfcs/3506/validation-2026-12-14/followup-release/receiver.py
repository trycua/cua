import gi,sys,json,time
gi.require_version('Gtk','4.0')
from gi.repository import Gtk,Gdk
name,path=sys.argv[1:]
def log(event,**kw):
    with open(path,'a') as f: f.write(json.dumps(dict(time_ns=time.monotonic_ns(),window=name,event=event,**kw))+'\n')
def activate(app):
    win=Gtk.ApplicationWindow(application=app,title=name)
    entry=Gtk.Entry(); win.set_child(entry); win.set_default_size(500,400)
    key=Gtk.EventControllerKey(); key.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
    def ev(kind,kv,kc,state):
        log(kind,key=Gdk.keyval_name(kv),code=kc,modifiers=int(state),text=entry.get_text())
        return False
    key.connect('key-pressed',lambda c,kv,kc,s: ev('press',kv,kc,s))
    key.connect('key-released',lambda c,kv,kc,s: ev('release',kv,kc,s))
    win.add_controller(key)
    entry.connect('changed',lambda e: log('text_changed',text=e.get_text()))
    win.connect('notify::is-active',lambda w,p: log('focus',active=w.is_active(),text=entry.get_text()))
    win.present(); entry.grab_focus(); log('ready',text=entry.get_text())
app=Gtk.Application(application_id='ai.cua.release.'+name)
app.connect('activate',activate); app.run([])
