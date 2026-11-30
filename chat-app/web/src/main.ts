import { browserStorage, clearDisplay, clearResume, outboxDenied, outboxKey, outboxPurgeKey, purgeOutbox, readDisplay, readOutbox, saveResume, seedDisplay, snapshot, takeResume, writeDisplay, writeOutbox } from './cache.ts';
import { createNavigation, readEntry } from './navigation.ts';
import { registerPwa } from './pwa.ts';
import { fileHead, upload } from './photos.ts';
import { createPreviews } from './previews.ts';
import { createSession, diagnose } from './session.ts';
import type { UiInput } from './session.ts';
import { initial, isConversationPane, restoreView, scopeKey, threadHead } from './state.ts';
import type { ViewRef } from './state.ts';
import { mount, phoneRail } from './view.ts';
import { postId, wsUrl } from './wire.ts';

const app=document.getElementById('app');
if (app) {
  const disk=browserStorage('localStorage'), scratch=browserStorage('sessionStorage');
  let denials:BroadcastChannel|undefined;
  try {denials=new BroadcastChannel(outboxPurgeKey);} catch { /* Storage events still cover a durable denial. */ }
  const boot=takeResume(scratch,seedDisplay({...initial(navigator.onLine),outbox:readOutbox(disk)},readDisplay(disk)));
  const home:ViewRef={pane:'home',channel:boot.s.channel};
  // The browser can prune early slots. The index bounds a rewind even with Forward entries.
  const index=()=>(window as Window & {navigation?:{currentEntry?:NavigationHistoryEntry}}).navigation?.currentEntry?.index;
  const update=Array.isArray(boot.marks), slot=readEntry(history.state);
  const reload=(performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming|undefined)?.type==='reload';
  const channelBound=(v:ViewRef)=>!v.recipient&&(isConversationPane(v.pane)||v.pane==='details');
  const resume=!update&&reload&&slot&&channelBound(slot.view)&&slot.depth+Number(!!slot.photo)<=(index()??history.length-1);
  const navigation=createNavigation(history,crypto.randomUUID(),home,update||!!resume,restoreSlot,index,()=>phoneRail.matches);
  const retired=reload&&navigation.retirePage();
  let state={...boot.s,...(resume?{pane:'channel' as const,channel:undefined}:restoreView(boot.s,navigation.view()))}, persisted=boot.s;
  let awaitingList=!!resume;
  history.scrollRestoration='manual';
  let pending:Extract<UiInput,{type:'select'|'open'|'thread'|'settings'|'details'}>|undefined;
  let notice=location.hash.slice(1)||undefined;
  if(notice) history.replaceState(history.state,'',location.pathname+location.search);
  function restoreSlot(view:ViewRef) {
    if(resume&&history.state?.run===slot.run&&channelBound(view)) {
      if(awaitingList&&navigator.onLine) return session.dispatch({type:'wait-list'});
      const {channel}=view;
      if(!channel||!state.channels.some(c=>c.id===channel)||!navigator.onLine&&!state.histories.has(scopeKey(channel))) return resetHome();
    }
    session.dispatch({type:'restore',view});
  }
  function resetHome() {
    navigation.reset(crypto.randomUUID());
    session.dispatch({type:'restore',view:{pane:'home'}});
  }
  function noticeHome() {if(state.pane!=='home') resetHome();}
  function openNotice() {
    if(notice===undefined||navigation.rewinding()||notice&&state.phase==='reconnecting') return;
    const route=new URLSearchParams(notice);notice=undefined;
    const channel=route.get('c'), thread=route.get('t'), decision=route.get('d');
    if(channel&&(thread===null||postId(thread))) {
      void session.openNotice(channel,thread??undefined).then(open=>{if(!open) noticeHome();});
    } else {
      const q=state.decisions.find(q=>q.id===decision);
      if(!q?.post_id||!state.channels.some(c=>c.id===q.channel)) return noticeHome();
      session.dispatch({type:'open',id:q.id});
    }
  }
  const previews=createPreviews(fetch,()=>{view.render(state,navigation.entryKey());});
  const view=mount(app,input=>{
    if(input.type==='refresh'&&input.source==='side') for(const store of settings) void store.refresh();
    if(input.type==='back') navigation.back();
    else if(navigation.rewinding()&&(input.type==='select'||input.type==='open'||input.type==='thread'||input.type==='settings'||input.type==='details')) pending=input;
    else session.dispatch(input);
  },boot.marks,id=>session.photo(id),path=>session.fileHead(path),()=>session.directory(),navigation,previews);
  const settings=[view.sections,view.archive];
  const session=createSession({
    upload,fileHead,previews,saveOutbox:items=>writeOutbox(disk,items),purgeOutbox:owns=>purgeOutbox(disk,owns),
    publishDenial:()=>denials?.postMessage('purge'),
    socket(events) {
      const ws=new WebSocket(wsUrl(location));
      ws.addEventListener('open',events.open);
      ws.addEventListener('message',e=>events.message(e.data));
      ws.addEventListener('close',events.close);
      return {send:text=>{if(ws.readyState !== WebSocket.OPEN) throw new Error('Socket closed'); ws.send(text);},close:()=>ws.close()};
    },
    timer(fn,ms) {const id=window.setTimeout(fn,ms);return ()=>window.clearTimeout(id);},
    online:()=>navigator.onLine,foreground:()=>document.visibilityState==='visible',now:()=>performance.now(),
    probe:signal=>diagnose(fetch,signal),uuid:()=>crypto.randomUUID(),onNavigate:navigation.push,
  },(next,activation)=>{
    if(next.phase==='identity'&&state.phase!=='identity') {pending=undefined;awaitingList=false;navigation.reset(crypto.randomUUID());}
    const current=navigation.view(), listChanged=next.channels!==state.channels;
    if(awaitingList&&(listChanged||(next.phase==='offline')!==(state.phase==='offline'))) {
      awaitingList=!listChanged;state=next;
      if(channelBound(current)) return restoreSlot(current);
    }
    // Keep the browser's intended slot while the session displays a neutral channel pane.
    if(!(awaitingList&&navigator.onLine&&!next.channel&&channelBound(current))) navigation.align(next);
    const home=state.pane!=='home'&&next.pane==='home';
    state=next;syncReload?.();
    const refresh=settings.filter(store=>store.link(next.phase,navigator.onLine&&document.visibilityState==='visible')||home);
    view.render(next,navigation.entryKey(),activation);
    for(const store of refresh) void store.refresh();
    if(next.phase==='identity') {clearDisplay(disk);persisted=next;}
    if(next.phase==='live' && (next.histories!==persisted.histories || next.channels!==persisted.channels ||
      next.decisions!==persisted.decisions || next.thread!==persisted.thread || next.channel!==persisted.channel ||
      (next.thread&&!next.histories.get(scopeKey(next.channel??''))?.rows.has(next.thread)&&
        next.heads.get(next.thread)?.row!==persisted.heads.get(next.thread)?.row))) {
      writeDisplay(disk,snapshot(next));persisted=next;
    }
    openNotice();
  },state);
  navigator.serviceWorker?.addEventListener('message',e=>{
    if(typeof e.data?.notice==='string') {notice=e.data.notice;openNotice();}
  });
  const place=(channel?:string)=>channel&&state.phase!=='identity'?` in ${channel.includes('+')?channel.replace(/^owner\+|\+owner$/,''):'#'+channel}`:'';
  let failedDrafts:typeof state.drafts|undefined;
  const syncReload=registerPwa(()=>{
    const [scope]=state.attempts.keys(), [answer]=state.answers.keys(), more=state.attempts.size+state.answers.size-1;
    if(more<0) return;
    const [channel]=scope?JSON.parse(scope) as [string,unknown]:[state.decisions.find(q=>q.id===answer)?.channel]; // submit only accepts scopeKey keys.
    return `Waiting on ${scope?'a send':'your answer to a decision'}${place(channel)}${more?` (+${more} more)`:''}. Open it and tap Retry if shown, then Reload.`;
  },()=>{const ok=saveResume(scratch,state,view.bookmarks());failedDrafts=ok?undefined:state.drafts;return ok;},()=>{
    if(failedDrafts) for(const [key,d] of state.drafts) if(d.text||d.share) {
      if(failedDrafts!==state.drafts) return 'Tap Reload to try again.';
      let where='';
      try {const [channel,thread]=JSON.parse(key);where=place(channel);
        const root=where&&postId(thread)?threadHead(state,channel,thread):undefined, label=root?.body.trim().slice(0,32)||root?.author;
        if(where&&thread) where=` in ${label?`the thread “${label}”`:'a thread'}${where}`;
      } catch { /* Unrecognized resume key. */ }
      return `Couldn't save your draft${where}. ${[d.text&&'Copy the text and clear the box',d.share&&'Uncheck “Also send to chat”'].filter(Boolean).join('. ')}. Then Reload.`;
    }
    failedDrafts=undefined;
  },()=>clearResume(scratch));
  const wake=()=>{
    if(!navigator.onLine||document.visibilityState!=='visible') for(const store of settings) store.link(state.phase,false);
    session.dispatch({type:'wake'});
  };
  let lease:AbortController|undefined, holding=false;
  function releaseOutbox(force=false) {
    const owner=lease;
    if(!owner) return;
    const release=()=>{
      lease=undefined;holding=false;owner.abort();
      if(document.visibilityState==='visible'&&!force) claimOutbox();
    };
    if(holding&&!force) session.dispatch({type:'outbox-close',release});
    // A forced unload cannot wait for the old RPC; a new owner relies on same-key dedupe.
    else {session.dispatch({type:'outbox-close'});release();}
  }
  function claimOutbox() {
    if(document.visibilityState!=='visible') {releaseOutbox();return;}
    if(lease||!navigator.locks) return;
    const owner=new AbortController();lease=owner;
    void navigator.locks.request(outboxKey,{signal:owner.signal},async()=>{
      if(owner.signal.aborted) return;
      holding=true;
      const release=new Promise<void>(done=>owner.signal.addEventListener('abort',()=>done(),{once:true}));
      session.dispatch({type:'outbox-open',items:readOutbox(disk)});
      if(outboxDenied(disk)) session.dispatch({type:'outbox-purge'});
      await release;
    }).catch(()=>{if(lease===owner) releaseOutbox(true);});
  }
  denials?.addEventListener('message',e=>{if(e.data==='purge') session.dispatch({type:'outbox-purge'});});
  addEventListener('online',wake); addEventListener('offline',wake);
  document.addEventListener('visibilitychange',()=>{claimOutbox();wake();});
  addEventListener('storage',e=>{
    if(e.key===outboxPurgeKey&&e.newValue==='1'&&outboxDenied(disk)) session.dispatch({type:'outbox-purge'});
    else if(e.key===outboxKey||e.key===null) session.dispatch({type:'outbox-sync',items:readOutbox(disk)});
  });
  const pop=(e:PopStateEvent)=>{
    view.hidePhoto();navigation.pop(e.state);
    if(pending&&!navigation.rewinding()) {
      const input=pending;pending=undefined;session.dispatch(input);
    }
  };
  addEventListener('popstate',pop);
  addEventListener('pagehide',e=>{view.hidePhoto();for(const store of settings) store.link(state.phase,false);releaseOutbox(true);if(!e.persisted) {removeEventListener('popstate',pop);session.stop();view.dispose();}});
  addEventListener('pageshow',e=>{if(e.persisted) {claimOutbox();wake();}});
  if(resume&&!retired) restoreSlot(slot.view);
  session.start();claimOutbox();
}
