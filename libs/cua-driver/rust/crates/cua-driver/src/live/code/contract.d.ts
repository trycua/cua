// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
// Script body, return JSON. Calls are synchronous, await is optional. Errors throw.
// Use view from the last reply for native row numbers or [x,y], or snapshot first.
type Find = {role?:string, name?:string, text?:string, nth?:number, native?:boolean}
type Locator = Find | string // string = DOM ref
type Target = number | [number,number] | Locator
type Row = {row?:number, ref?:string, role:string, name:string, value?:string}
type Snap = {id?:string, view?:number, rows:Row[], tree?:string, url?:string}
type App = {pid:number, name:string, frontWindowId:number|null, windows:{id:number,title:string}[]}
type Download = {request:string,ref:string,destinationRoot?:string,timeoutMs?:number}
interface Cua {
  apps(): App[]
  window(ref?:string|number|{pid?:number,windowId?:number,title?:string}): Win // name, pid or selected
  launch(name:string, opts?:{urls?:string[]}): Win
  desktop(): {width:number,height:number}
  readonly clipboard: Clip
  sleep(ms:number): void
}
interface Clip { read():string|null; write(text:string):void }
declare const cua: Cua
interface Win {
  readonly pid:number; readonly windowId:number; readonly title:string
  snapshot(opts?:{since?:string,query?:string,tree?:boolean,image?:boolean,maxDim?:number,screenshot_format?:"jpeg"|"png",screenshot_quality?:number,native?:boolean}): Snap
  query(find:Find): Row[]
  waitFor(find:Find, opts?:{timeoutMs?:number,gone?:boolean}): Row[]
  zoom(rect:[number,number,number,number]): void // native x1,y1,x2,y2
  click(t:Target, opts?:{button?:"left"|"middle"|"right",count?:1|2|3,modifiers?:string[]}): void
  hover(t:Target):void; drag(from:Target,to:Target):void
  scroll(t:Target,dir:"up"|"down"|"left"|"right",amount?:number):void
  type(text:string,t?:Target,opts?:{replace?:boolean,submit?:boolean}):void
  set(t:number|Locator,value:string):void; key(combo:string,t?:Target):void
  menu(path:string[]):void; focus():void // focus requires --foreground
  resize(width:number,height:number):void; close():void
  attach(opts?:{strategy?:"existing_profile",profile?:{mode:"isolated_new"|"isolated_named",name?:string}}):Win
  goto(url:string):void; select(t:Locator,opt:string|{label?:string,value?:string}):void
  upload(t:Locator,files:string[]):void; dialog(action:"inspect"|"accept"|"dismiss",promptText?:string):unknown
  download(t:Locator,opts?:{destinationRoot?:string,timeoutMs?:number}):Download // last call, then browser_download for host approval
  tabs():{id:string,title:string,url:string,active:boolean|null}[]; tab(id:string):Win
}
