import { detailsTabs, sameView } from './state.ts';
import type { ViewRef } from './state.ts';
import { agentId, count, dmId, named, postId, record } from './wire.ts';
import type { PostId } from './wire.ts';

type Entry = {atmNav:1;run:string;id:number;depth:number;view:ViewRef;post?:PostId;photo?:true;retired?:true|'pass';skipDashboard?:number;pageVisit?:string};
type Port = Pick<History,'state'|'length'|'pushState'|'replaceState'|'go'|'back'>;
export function readEntry(value:unknown):Entry|undefined {
  const e=record(value), v=record(e?.view);
  if(e?.atmNav!==1||!named(e.run)||!count(e.id)||!count(e.depth)||e.depth>e.id||(e.photo!==undefined&&e.photo!==true)||!v) return;
  const {pane,channel,thread,detail,recipient}=v, tab=record(detail);
  if((pane!=='home'&&pane!=='channel'&&pane!=='thread'&&pane!=='settings'&&pane!=='details')||(pane==='home')!==(e.depth===0)||
    (channel!==undefined&&!named(channel))||(pane==='thread'? !channel||!postId(thread) : thread!==undefined)||
    (pane==='details'? !channel||!tab||!detailsTabs.some(name=>name===tab.tab)||
      (tab.page!==undefined&&(tab.tab!=='dashboard'||typeof tab.page!=='string'||!/^[a-z0-9][a-z0-9-]{0,47}$/.test(tab.page))) : detail!==undefined)||
    (recipient!==undefined&&(pane!=='channel'||!agentId(recipient)||channel!==dmId(recipient)||e.post!==undefined))||
    (e.post!==undefined&&(pane!=='channel'||!postId(e.post)))||
    (e.retired!==undefined&&(e.retired!==true&&e.retired!=='pass'||tab?.tab!=='dashboard'||tab.page!==undefined))||
    (e.skipDashboard!==undefined&&(!count(e.skipDashboard)||!e.skipDashboard||e.skipDashboard>=e.depth))) return;
  return e as Entry;
}

export function createNavigation(h:Port,run:string,home:ViewRef,resume:boolean,restore:(view:ViewRef)=>void, index:()=>number|undefined,phone:()=>boolean) {
  const prior=readEntry(h.state), visit=run; // A resumed run can span several documents; a reader cannot.
  let current:Entry|undefined, serial=0, rewind=false, skipping=false, closing:number|undefined, stale:string|undefined;
  function write(depth:number,id:number,view:ViewRef,push=false,post?:PostId,skipDashboard?:number) {
    const entry:Entry={atmNav:1,run,depth,id,view,post,skipDashboard,pageVisit:view.detail?.page?visit:undefined};
    try { if(push) h.pushState(entry,'');else h.replaceState(entry,''); }
    catch { return false; }
    current=entry;return true;
  }
  function anchor(from?:Entry) {
    current=undefined;
    if(from) {
      const depth=from.depth+Number(from.photo===true), steps=Math.min(depth,index()??(depth<h.length?depth:0));
      if(steps>0) try {
        // A reset during photo Back anchors from the slot reported by popstate.
        if(closing!==undefined&&from.run!==run) skipping=true;
        else {h.go(-steps);rewind=true;}
        stale=from.run;return;
      } catch { /* History unavailable. */ }
    }
    write(0,0,home);
  }
  function retire(e:Entry) {
    if(index()===0) return false;
    const slot:Entry=e.retired?e:{...e,view:{...e.view,detail:{tab:'dashboard'}},retired:true};
    try {if(slot!==e) h.replaceState(slot,'');h.back();} catch {return false;}
    if(current===e) current=slot;
    skipping=true;return true;
  }
  if(resume&&prior) {current=prior;run=prior.run;serial=prior.id;}
  else anchor(prior);
  return {
    retirePage() {return !!(current&&(current.view.detail?.page||current.retired)&&retire(current));},
    openPhoto() {
      if(current&&!current.photo) try {
        const slot={...current,photo:true as const};h.pushState(slot,'');current=slot;
      } catch { /* In-app dismissal still works. */ }
    },
    backPhoto() {
      const slot=readEntry(h.state);
      if(current?.photo&&slot?.photo&&slot.run===run&&slot.id===current.id) try {
        if(closing===undefined) h.back();closing=current.id;return true;
      } catch { /* History unavailable. */ }
      return false;
    },
    push(view:ViewRef,post?:PostId,notice=false) {
      if(!current) return false;
      if(sameView(view,current.view)&&(!post||post===current.post)) return true;
      if(current.view.detail?.page&&!view.detail?.page) {
        if(view.pane==='channel'&&view.channel===current.view.channel&&!post) {
          if(!notice) return false;
          // Return to the main chat below its catalogue, reader and optional photo.
          const steps=2+Number(!!current.photo);
          if(current.depth>2&&(index()??steps)>=steps) try {h.go(-steps);skipping=true;return false;}
          catch { /* Fall back to replacing the reader if its chat slot is unavailable. */ }
        }
        // Use the reader's slot for the destination, including a borrowed photo slot if open.
        return write(current.depth+Number(!!current.photo),++serial,view,false,post,current.depth>1?current.depth-1:undefined);
      }
      return write(current.depth+1,++serial,view,!current.photo,post);
    },
    pop(value:unknown) {
      // A rewind lands at Home even if the slot was replaced in the meantime.
      const e=rewind?undefined:readEntry(value);
      // A traversal over a consumed reader/list must not paint Details in between.
      if(e?.run===run) {
        if(e.retired==='pass') {
          const forward=current&&current.depth<e.depth;
          if(forward||(index()??e.depth)>0) {h.go(forward?1:-1);skipping=true;return;}
        }
        if(current?.skipDashboard!==undefined&&e.depth>=current.skipDashboard&&e.depth<current.depth&&
          e.view.detail?.tab==='dashboard'&&(index()??e.depth)>0) {
          const slot:Entry={...e,view:{...e.view,detail:{tab:'dashboard'}},photo:undefined,retired:'pass'};
          try {h.replaceState(slot,'');h.back();skipping=true;return;} catch { /* History unavailable. */ }
        }
        // A borrowed photo shares the reader's id. Retire both, including during this visit.
        if(e.retired===true||e.view.detail?.page&&(e.pageVisit!==visit||current?.retired===true&&e.id===current.id)) {
          if(!retire(e)) {skipping=false;closing=undefined;anchor();restore(home);}
          return;
        }
      }
      const origin=closing;closing=undefined;rewind=skipping=false;
      // A notification may have selected a new view during asynchronous Back.
      if(current&&!current.photo&&e?.run===run&&e.id===origin&&write(e.depth+1,current.id,current.view,true,current.post)) return;
      // On a phone, Back from a conversation passes every slot below it and lands at Home.
      if(e?.run===run&&!(phone()&&current?.view.pane==='channel'&&e.depth&&e.depth<current.depth)) {
        const overlay=e.id===current?.id&&sameView(e.view,current.view)&&e.photo!==current.photo;
        current=e;serial=Math.max(serial,e.id);if(!overlay) restore(e.view);return;
      }
      anchor(e?.run===run||e?.run===stale?e:undefined);
      restore(home);
    },
    rewinding:()=>rewind||skipping,
    align({pane,channel,thread,detail,recipient}:ViewRef) {
      const view={pane,channel,thread,detail,recipient};
      if(pane==='home'&&current?.depth) {home=view;anchor(current);return;}
      if(current&&(!sameView(view,current.view)||recipient!==current.view.recipient)&&write(current.depth+Number(!!current.photo&&pane!=='home'),current.photo?++serial:current.id,view,false,undefined,current.skipDashboard)&&pane==='home') home=view;
    },
    reset(nextRun:string) {run=nextRun;serial=0;home={pane:'home'};anchor(current);},
    back() {if(current?.depth||current?.photo) h.back();},
    entryKey:()=>current?.id,
    view:()=>current?.view??home,
  };
}
