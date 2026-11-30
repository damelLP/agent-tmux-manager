import { expect, it } from 'vitest';
import { createNavigation, readEntry } from '../src/navigation.ts';
import { initial, restoreView } from '../src/state.ts';
import type { ViewRef } from '../src/state.ts';
import type { ChannelRow } from '../src/wire.ts';

const home={pane:'home'} as const, channel={pane:'channel',channel:'demo'} as const;
const thread={...channel,pane:'thread',thread:'m9'} as const;
const settings={...channel,pane:'settings'} as const;
const files={...channel,pane:'details',detail:{tab:'files'}} as const;
const members={...files,detail:{tab:'members'}} as const;
const dashboard={...files,detail:{tab:'dashboard'}} as const;
const reader={...dashboard,detail:{tab:'dashboard',page:'status'}} as const;
const entry=(view:ViewRef,depth=0,id=depth,run='old')=>({atmNav:1,run,id,depth,view});

function fixture(state:unknown=null,available?:number) {
  const restored:ViewRef[]=[], pushed:unknown[]=[], steps:number[]=[];
  const port={length:4,state,pushState(v:unknown){this.state=v;pushed.push(v);},replaceState(v:unknown){this.state=v;},
    go(n:number){steps.push(n);},back(){this.go(-1);}};
  const nav=(resume=false,phone=false,run='new')=>createNavigation(port,run,home,resume,v=>restored.push(v),()=>available,()=>phone);
  const pop=(n:ReturnType<typeof nav>,v:unknown)=>{port.state=v;n.pop(v);};
  return {port,nav,pop,pushed,steps,restored};
}

it('rejects states that cannot be restored as app history',()=>{
  for(const v of [null,{...entry(home),atmNav:2},entry(home,0.5),entry(home,-1),entry(home,2,1),
    {...entry(thread,2),view:{pane:'thread',channel:'demo'}},
    {...entry(thread,2),view:{...thread,thread:'m009'}},entry(thread,0),
    {...entry(channel,1),post:'m009'}]) expect(readEntry(v)).toBeUndefined();
  expect(readEntry(entry(thread,2))).toMatchObject(entry(thread,2));
});

it('retires only the reloaded Dashboard page slot and skips it on Forward',()=>{
  const catalog={...files,detail:{tab:'dashboard'}} as const;
  const page={...catalog,detail:{tab:'dashboard',page:'release-03'}} as const;
  const list=entry(catalog,2), h=fixture(entry(page,3),3), nav=h.nav(true);
  expect(nav.retirePage()).toBe(true);
  const retired=h.port.state;
  expect(retired).toMatchObject(entry(catalog,3));
  expect(h.steps).toEqual([-1]);expect(h.pushed).toEqual([]);
  h.pop(nav,list);expect(nav.view()).toEqual(catalog);expect(nav.retirePage()).toBe(false);
  const reloaded=h.nav(true);
  h.pop(reloaded,retired);expect(h.steps).toEqual([-1,-1]);expect(h.restored).toEqual([catalog]);
  h.pop(reloaded,list);reloaded.back();h.pop(reloaded,entry(channel,1));
  expect(h.steps).toEqual([-1,-1,-1]);expect(reloaded.view()).toEqual(channel);
});

it.each([thread,{...channel,channel:'other'} as const])('leaving a Dashboard reader for $pane replaces its slot and skips the covered list',target=>{
  const catalog={...files,detail:{tab:'dashboard'}} as const;
  const page={...catalog,detail:{tab:'dashboard',page:'status'}} as const;
  const h=fixture(entry(page,3),2), nav=h.nav(true);
  expect(nav.push(target)).toBe(true);
  const destination=h.port.state;
  expect(readEntry(destination)).toMatchObject({depth:3,view:target});expect(h.pushed).toEqual([]);
  h.pop(nav,entry(catalog,2));
  const skipped=h.port.state;
  expect(nav.rewinding()).toBe(true);expect(h.restored).toEqual([]);expect(h.steps).toEqual([-1]);
  h.pop(nav,entry(channel,1));
  expect(nav.rewinding()).toBe(false);expect(h.restored).toEqual([channel]);
  h.pop(nav,skipped);expect(h.steps).toEqual([-1,1]);expect(h.restored).toEqual([channel]);
  h.pop(nav,destination);expect(h.restored).toEqual([channel,target]);
});

it('leaving over a borrowed photo slot cannot revive its Dashboard reader',()=>{
  const catalog={...files,detail:{tab:'dashboard'}} as const;
  const page={...catalog,detail:{tab:'dashboard',page:'status'}} as const;
  const reader=entry(page,3), h=fixture(reader), nav=h.nav(true);
  expect(nav.push(channel)).toBe(false);expect(h.port.state).toEqual(reader);
  nav.openPhoto();expect(nav.push(thread)).toBe(true);
  const destination=h.port.state;
  expect(readEntry(destination)).toMatchObject({depth:4,view:thread});
  h.pop(nav,reader);const skippedPage=h.port.state;
  h.pop(nav,entry(catalog,2));const skippedList=h.port.state;
  expect(h.restored).toEqual([]);expect(h.steps).toEqual([-1,-1]);
  h.pop(nav,entry(channel,1));h.pop(nav,skippedList);h.pop(nav,skippedPage);h.pop(nav,destination);
  expect(h.steps).toEqual([-1,-1,1,1]);expect(h.restored).toEqual([channel,thread]);
});

it('uses the existing main-chat slot for an explicit notification but not for a picker reselect',()=>{
  const h=fixture(entry(reader,3),3), nav=h.nav(true,true);
  expect(nav.push(channel)).toBe(false);expect(h.steps).toEqual([]);
  nav.push(channel,undefined,true);
  expect(h.steps).toEqual([-2]);expect(nav.rewinding()).toBe(true);expect(h.pushed).toEqual([]);
  h.pop(nav,entry(channel,1));expect(h.restored).toEqual([channel]);expect(nav.rewinding()).toBe(false);
  nav.back();h.pop(nav,entry(home));expect(h.restored).toEqual([channel,home]);
});

it('retires a borrowed photo and the underlying reader before restoring the Dashboard catalogue',()=>{
  const h=fixture(), nav=h.nav();
  nav.push(channel);nav.push(dashboard);const list=h.port.state;
  nav.push(reader);const under=h.port.state;nav.openPhoto();
  expect(nav.retirePage()).toBe(true);const retiredPhoto=h.port.state;
  h.pop(nav,under);const retiredReader=h.port.state;
  expect(h.steps).toEqual([-1,-1]);expect(h.restored).toEqual([]);
  h.pop(nav,list);expect(h.restored).toEqual([dashboard]);
  h.pop(nav,retiredPhoto);h.pop(nav,retiredReader);expect(h.steps).toEqual([-1,-1,-1,-1]);
  expect(h.restored).toEqual([dashboard]);h.pop(nav,list);expect(nav.view()).toEqual(dashboard);
});

it('rejects a previous document’s reader on Forward but restores a newly opened reader',()=>{
  const h=fixture(entry(dashboard,2),2), first=h.nav(true);
  first.push(reader);const old=h.port.state;
  h.pop(first,entry(dashboard,2));h.restored.length=0;
  const reloaded=h.nav(true,false,'reloaded');
  h.pop(reloaded,old);expect(h.steps).toEqual([-1]);expect(h.restored).toEqual([]);
  const retired=h.port.state;
  h.pop(reloaded,entry(dashboard,2));
  h.pop(reloaded,retired);expect(h.steps).toEqual([-1,-1]);expect(h.restored).toEqual([dashboard]);
  h.pop(reloaded,entry(dashboard,2));reloaded.push(reader);const fresh=h.port.state;
  h.pop(reloaded,entry(dashboard,2));h.pop(reloaded,fresh);
  expect(h.restored).toEqual([dashboard,dashboard,dashboard,reader]);expect(h.steps).toEqual([-1,-1]);
});

it('accepts Settings as a non-root entry with no thread or linked post',()=>{
  expect(readEntry(entry(settings,1))).toEqual(entry(settings,1));
  for(const v of [entry(settings),{...entry(settings,1),view:{...settings,thread:'m9'}},
    {...entry(settings,1),post:'m9'}]) expect(readEntry(v)).toBeUndefined();
});

it('accepts old conversation entries and validates the Details scope and tab',()=>{
  expect(readEntry(entry(channel,1))).toEqual(entry(channel,1));
  expect(readEntry(entry(files,2))).toEqual(entry(files,2));
  const page={...files,detail:{tab:'dashboard',page:'release-03'}} as const;
  expect(readEntry(entry(page,2))).toEqual(entry(page,2));
  for(const view of [{...files,detail:{tab:'about'}},{...files,detail:undefined},
    {...files,channel:undefined},{...files,thread:'m9'},{...channel,detail:files.detail},
    {...files,detail:{tab:'members',page:'release-03'}},{...page,detail:{tab:'dashboard',page:'../release'}}]) {
    expect(readEntry({...entry(files,2),view})).toBeUndefined();
  }
});

it('resumes a pending recipient by exact address and refuses a mismatched scope or linked post',()=>{
  const pending={pane:'channel',channel:'learning/subject-tutor+owner',recipient:'learning/subject-tutor'} as const;
  const forged={...pending,channel:'demo/lead+owner'};
  expect(readEntry(entry(forged,1))).toBeUndefined();
  expect(readEntry({...entry(pending,1),post:'m10'})).toBeUndefined();
  expect(readEntry(entry(pending,1))?.view).toEqual(pending);
  const s={...initial(),channel:'demo'};
  expect(restoreView(s,pending)).toEqual(pending);
  const prior=fixture(entry(pending,1));
  const resumed=createNavigation(prior.port,'new',home,true,()=>{},()=>1,()=>false);
  resumed.align(pending);
  expect(resumed.view()).toEqual(pending);
});

it('restores a gone Details channel to the selected conversation or Home',()=>{
  const fallback:ChannelRow={id:'other',kind:'project',section:'channel',members:[],former:[],writable:true,activity_seq:0,unread:0};
  expect(restoreView({...initial(),channel:'other',channels:[fallback]},files)).toMatchObject({pane:'channel',channel:'other'});
  expect(restoreView(initial(),files)).toMatchObject({pane:'home'});
  expect(restoreView({...initial(),channel:'demo'},files)).toEqual({pane:'home',channel:undefined});
  expect(restoreView({...initial(),channels:[{...fallback,id:'demo'}]},files)).toMatchObject(files);
});

it('replaces a Details tab without adding a Back step, then pushes a thread',()=>{
  const h=fixture(),nav=h.nav();
  nav.push(channel);nav.push(files);
  const key=nav.entryKey();
  nav.align(members);
  expect(nav.entryKey()).toBe(key);
  const selected=h.port.state;
  nav.push(thread);
  expect(h.pushed.map(v=>readEntry(v)?.depth)).toEqual([1,2,3]);
  h.pop(nav,selected);
  expect(h.restored).toEqual([members]);
});

it.each([home,channel,thread,files])('borrows one same-view photo slot without changing the scroll key ($pane)',view=>{
  const h=fixture(),nav=h.nav();nav.push(view);
  const origin=h.port.state, key=nav.entryKey(), before=h.pushed.length;
  nav.openPhoto();nav.openPhoto();const slot=h.port.state;
  expect(h.pushed).toHaveLength(before+1);
  expect(slot).toEqual({...origin as object,photo:true});expect(nav.entryKey()).toBe(key);
  nav.backPhoto();nav.backPhoto();expect(h.steps).toEqual([-1]);h.pop(nav,origin);
  expect(h.restored).toEqual([]);h.pop(nav,slot);expect(h.restored).toEqual([]);
  nav.push(settings);expect(readEntry(h.port.state)?.depth).toBe((readEntry(origin)?.depth??0)+1);
  nav.backPhoto();expect(h.steps).toEqual([-1]);h.pop(nav,origin);expect(h.restored).toEqual([view]);
});
it('keeps a real navigation made before a requested photo Back is delivered',()=>{
  const h=fixture(),nav=h.nav();nav.push(channel);const origin=h.port.state;
  nav.openPhoto();nav.backPhoto();nav.push(thread);h.pop(nav,origin);
  expect(nav.view()).toEqual(thread);expect(readEntry(h.port.state)).toMatchObject({view:thread,depth:2});expect(h.restored).toEqual([]);
});
it('stays on the denied Home when reset races the pending photo Back',()=>{
  const h=fixture();let at=0;
  const nav=createNavigation(h.port,'old',home,false,v=>h.restored.push(v),()=>at,()=>true);
  const slots=[h.port.state];
  nav.push(channel);slots.push(h.port.state);
  nav.push(files);slots.push(h.port.state);
  nav.openPhoto();slots.push(h.port.state);at=3;
  nav.backPhoto();nav.reset('denied');nav.align(home);
  // Native traversals are relative to the entry reached by the previous one.
  // Slot zero is the app's Home; the preceding slot belongs to another document.
  for(const step of h.steps) {
    at+=step;expect(at,'traversal must not leave the app').toBeGreaterThanOrEqual(0);
    h.pop(nav,slots[at]);slots[at]=h.port.state;
  }
  expect(at).toBe(0);
  expect(readEntry(h.port.state)).toMatchObject({view:home,run:'denied',depth:0});
  expect(h.restored.every(view=>view.pane==='home')).toBe(true);
  expect(nav.rewinding()).toBe(false);
});
it('finishes resetting to Home after photo Back cannot retire the reader',()=>{
  // The browser pruned Home; the earliest slot is a reader from a previous visit.
  const prior={...entry(reader,3),pageVisit:'earlier'}, h=fixture(prior);
  let at=0;
  const nav=createNavigation(h.port,'reloaded',home,true,v=>h.restored.push(v),()=>at,()=>false);
  nav.openPhoto();at=1;nav.backPhoto();
  expect(h.steps.shift()).toBe(-1);
  at=0;h.pop(nav,prior);
  const root=h.port.state;
  expect(h.restored).toEqual([home]);
  expect(h.steps).toEqual([]);
  expect(nav.push(channel)).toBe(true);at=1;
  nav.reset('denied');
  // Deliver only traversals actually queued by reset, without another user Back.
  for(const step of h.steps) {
    at+=step;expect(at).toBe(0);
    h.pop(nav,root);
  }
  expect(nav.rewinding()).toBe(false);
  expect(readEntry(h.port.state)).toMatchObject({view:home,run:'denied',depth:0});
});
it('rewinds the extra photo slot on ordinary reload; resume does not reopen an attachment',()=>{
  const state={...entry(files,2),photo:true}, h=fixture(state);
  h.nav();expect(h.steps).toEqual([-3]);expect(fixture(state).nav(true).view()).toEqual(files);
});
it('does not back over the origin when writing a photo slot fails',()=>{
  const h=fixture(),nav=h.nav();nav.push(channel);h.port.pushState=()=>{throw Error('blocked');};
  nav.openPhoto();nav.backPhoto();expect(h.steps).toEqual([]);
});

it('rewinds Settings on ordinary reload and resumes it after a worker update',()=>{
  const loading=fixture(entry(settings,1));
  const reset=loading.nav();
  expect(loading.steps).toEqual([-1]);
  loading.pop(reset,entry(home));
  expect(reset.view()).toEqual(home);
  const updating=fixture(entry(settings,1));
  const resumed=updating.nav(true);
  expect(updating.steps).toEqual([]);
  expect(resumed.view()).toEqual(settings);
  resumed.back();
  expect(updating.steps).toEqual([-1]);
});

it('pushes actual selections, restores a popped entry and gives a new branch its own key',()=>{
  const h=fixture(),nav=h.nav();
  expect(nav.push(channel)).toBe(true);
  const first=h.port.state;
  nav.push(channel);nav.push(thread);
  const before=nav.entryKey();
  expect(h.pushed.map(v=>readEntry(v)?.depth)).toEqual([1,2]);
  nav.back();expect(h.steps).toEqual([-1]);
  h.pop(nav,first);
  expect(h.restored).toEqual([channel]);
  expect(h.pushed).toHaveLength(2);
  nav.push(channel,'m10'); // Open a linked post in the same conversation at a different anchor.
  expect(h.pushed.map(v=>readEntry(v)?.depth)).toEqual([1,2,2]);
  expect(nav.entryKey()).not.toBe(before);
});

it('on a phone, Back from a conversation rewinds past the slots below it without rewriting them',()=>{
  const h=fixture(), nav=h.nav(false,true), root=h.port.state;
  const second={...channel,channel:'other'} as const;
  nav.push(channel);nav.push(files);const below=h.port.state;
  expect(nav.push(second,'m10')).toBe(true);
  // Opening the second conversation still stacks; only Back folds.
  expect(readEntry(h.port.state)).toMatchObject({view:second,depth:3,post:'m10'});expect(h.steps).toEqual([]);
  h.pop(nav,below);
  expect(h.steps).toEqual([-2]);expect(nav.rewinding()).toBe(true);
  expect(h.port.state).toBe(below);expect(h.restored).toEqual([home]);
  h.pop(nav,root);
  expect(nav.rewinding()).toBe(false);expect(readEntry(h.port.state)).toMatchObject({view:home,depth:0});
  expect(h.steps).toEqual([-2]);expect(h.restored).toEqual([home,home]);
});

it('on a phone, Back still closes a thread first and lands on the Home slot as written',()=>{
  const h=fixture(), nav=h.nav(false,true), root=h.port.state;
  nav.push(channel);const chat=h.port.state;nav.push(thread);
  h.pop(nav,chat);
  expect(h.restored).toEqual([channel]);expect(h.port.state).toBe(chat);
  h.pop(nav,root);
  expect(h.restored).toEqual([channel,home]);expect(h.port.state).toBe(root);
  expect(h.steps).toEqual([]);expect(nav.rewinding()).toBe(false);
});

it('folds only on a phone and only going back',()=>{
  let phone=false;
  const h=fixture(), nav=createNavigation(h.port,'new',home,false,v=>h.restored.push(v),()=>undefined,()=>phone);
  const second={...channel,channel:'other'} as const;
  nav.push(channel);const first=h.port.state;nav.push(second);const top=h.port.state;
  h.pop(nav,first);
  expect(h.restored).toEqual([channel]);
  phone=true;h.pop(nav,top);
  expect(h.restored).toEqual([channel,second]);expect(h.steps).toEqual([]);
  // The stack was built in the wide layout; Back in the phone layout skips it.
  h.pop(nav,first);
  expect(h.steps).toEqual([-1]);expect(h.restored).toEqual([channel,second,home]);
});

it('dedupes the same linked post, including after Back, but pushes a different post',()=>{
  const h=fixture(),nav=h.nav();
  nav.push(channel,'m9');
  const first=h.port.state;
  expect(nav.push(channel,'m9')).toBe(true);
  expect(h.pushed).toEqual([first]);
  nav.push(channel,'m10');
  expect(h.pushed.map(v=>readEntry(v)?.depth)).toEqual([1,2]);
  h.pop(nav,first);
  expect(h.restored).toEqual([channel]);
  expect(nav.push(channel,'m9')).toBe(true);
  expect(h.pushed).toHaveLength(2);
});

it('still dedupes an ordinary tap on the current channel after a linked open',()=>{
  const h=fixture(),nav=h.nav();
  nav.push(channel,'m9');
  expect(nav.push(channel)).toBe(true);
  expect(h.pushed).toHaveLength(1);
});

it('rewinds only a recognized app run on reload, never reviving its Forward view',()=>{
  const h=fixture(entry(thread,2)),nav=h.nav();
  expect(h.steps).toEqual([-2]);expect(nav.push(channel)).toBe(false);
  h.pop(nav,entry(home));
  const root=h.port.state;
  expect(readEntry(root)).toMatchObject({view:home,run:'new',depth:0});
  h.pop(nav,entry(channel,1));
  expect(h.restored.every(v=>v.pane==='home')).toBe(true);
  expect(h.steps).toEqual([-2,-1]);
  h.pop(nav,root);
  nav.back();expect(h.steps).toEqual([-2,-1]); // App button never intercepts root Back.
});

it.each([['foreign state',{view:thread}],['an older run',entry(thread,2)]])('reanchors after a pop to %s so the next tap works',(_label,value)=>{
  const h=fixture(),nav=h.nav();
  nav.push(channel);
  h.pop(nav,value);
  expect(h.restored).toEqual([home]);
  expect(h.steps).toEqual([]); // No rewind by an unrecognized depth.
  expect(h.pushed).toHaveLength(1); // Restore itself never pushes.
  expect(nav.push(channel)).toBe(true);
  expect(h.pushed.map(v=>readEntry(v)?.depth)).toEqual([1,1]);
});

it('reanchors if the reload rewind lands on unknown state',()=>{
  const h=fixture(entry(thread,2)),nav=h.nav();
  expect(h.steps).toEqual([-2]);
  h.pop(nav,null);
  expect(h.restored).toEqual([home]);
  expect(h.pushed).toEqual([]);
  expect(nav.push(channel)).toBe(true);
  expect(readEntry(h.port.state)).toMatchObject({run:'new',depth:1,view:channel});
});

it('reanchors at the earliest remaining app entry after the browser prunes Home',()=>{
  const h=fixture(entry(thread,48),2),nav=h.nav();
  expect(h.steps).toEqual([-2]);
  expect(nav.push(channel)).toBe(false);
  h.pop(nav,entry(channel,46));
  expect(readEntry(h.port.state)).toMatchObject({run:'new',depth:0,view:home});
  expect(nav.push(channel)).toBe(true);
  expect(readEntry(h.port.state)?.depth).toBe(1);
});

it('keeps the existing Back position for an explicitly resumed worker update',()=>{
  const h=fixture(entry(thread,2)),nav=h.nav(true);
  expect(h.steps).toEqual([]);
  nav.back();expect(h.steps).toEqual([-1]);
  h.pop(nav,entry(channel,1));
  expect(h.restored).toEqual([channel]);
});
