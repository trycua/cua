// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// JS/TS body, optional await, return JSON. {} lists open apps. Check cua.apps() before launch.
// Web pages: cua.window(pid).attach() binds an existing CDP window with host approval.
// Batch known actions. The last window returns a fresh view automatically, including dialog changes.
// const w=cua.window(); w.set({name:"Email"},"a@example.test"); w.click({name:"Next"})
type Find = {role?:string, name?:string, text?:string, nth?:number, native?:boolean}
type Locator = Find | string // string = DOM ref
type Target = number | [number,number] | Locator
type Row = {row?:number, ref?:string, role:string, name:string, value?:string, selected?:boolean}
type Snap = {id?:string, view?:number, window_id?:number, rows:Row[], tree?:string, url?:string}
type Browser = {engine:string,product:string,cdp:"attach"|"attached"|"unavailable",activeTabHint?:string}
type App = {pid:number,name:string,window_id:number|null,browser?:Browser,windows:{window_id:number,title:string,front:boolean|null}[]}
type Download = {request:string,ref:string,destinationRoot?:string,timeoutMs?:number}
type ImageOptions = {format?:"jpeg"|"png",quality?:number,max_width?:number}
interface Clip { read():string|null; write(text:string):void }
declare const cua: Cua
interface Cua {
  apps():App[]; window(ref?:string|number|{pid?:number,window_id?:number,title?:string}):Win // name, PID or last selection
  launch(name:string,opts?:{urls?:string[]}):Win; desktop(opts?:ImageOptions):{width:number,height:number}
  readonly clipboard:Clip; sleep(ms:number):void
}
interface Win {
  readonly pid:number; readonly window_id:number; readonly title:string
  attach(opts?:{strategy?:"existing_profile",profile?:{mode:"isolated_new"|"isolated_named",name?:string}}):Win // persists on cua.window()
  tabs():{id:string,title:string,url:string,active:boolean|null}[]; tab(id:string):Win
  goto(url:string):void; select(t:Locator,opt:string|{label?:string,value?:string}):void
  snapshot(opts?:ImageOptions & {since?:string,query?:string,tree?:boolean,image?:boolean,native?:boolean}):Snap
  query(find:Find):Row[]; waitFor(find:Find,opts?:{timeoutMs?:number,gone?:boolean}):Row[]
  set(t:number|Locator,value:string):void // replace text or choose a native combo option directly
  click(t:Target,opts?:{button?:"left"|"middle"|"right",count?:1|2|3,modifiers?:string[]}):void
  hover(t:Target):void; drag(from:Target,to:Target):void
  scroll(t:Target,dir:"up"|"down"|"left"|"right",amount?:number):void
  type(text:string,t?:Target,opts?:{replace?:boolean,submit?:boolean}):void; key(combo:string,t?:Target):void
  zoom(rect:[number,number,number,number]):void // native x1,y1,x2,y2
  menu(path:string[]):void; focus():void // focus requires --foreground
  resize(width:number,height:number):void; close():void
  upload(t:Locator,files:string[]):void; dialog(action:"inspect"|"accept"|"dismiss",promptText?:string):unknown
  download(t:Locator,opts?:{destinationRoot?:string,timeoutMs?:number}):Download // last call, then browser_download for host approval
}
