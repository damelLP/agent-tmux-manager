import assert from 'node:assert/strict';
import {once} from 'node:events';
import {mkdirSync,renameSync,rmSync,writeFileSync} from 'node:fs';
import {createServer} from 'node:http';
import {join} from 'node:path';
import {pathToFileURL} from 'node:url';
import {setInterval as ticks} from 'node:timers/promises';
import {journal,realRig,topics} from './real-rig.mjs';
import {touchDrag} from './touch.mjs';
import {photosBrowser} from './photos.browser.mjs';

const viewport={width:412,height:915};
const pending='Which real option should we select?', provisional='Confirm the provisional option?', tag='Real <b>literal</b> with @owner';
const channel='demo';
const draft=(page,kind='channel')=>page.locator(`#${kind}-form textarea`);
const send=(page,kind='channel')=>page.locator(`#${kind}-form button[type=submit]`);
const post=(page,id,box='posts')=>page.locator(`#${box} article[data-post-id="${id}"]`);
const decisionNotice=(page,id)=>page.evaluate(id=>navigator.serviceWorker.dispatchEvent(
  new MessageEvent('message',{data:{notice:`d=${id}`}})),id);
function dom(page,selector,text='') {
  return page.evaluate(([sel,copy])=>new Promise(resolve=>{
    const observer=new MutationObserver(check);
    function check(){if([...document.querySelectorAll(sel)].some(e=>e.textContent.includes(copy))){observer.disconnect();resolve();}}
    observer.observe(document,{subtree:true,attributes:true,childList:true,characterData:true});check();
  }),[selector,text]);
}
const phase=(page,name)=>dom(page,`#app[data-phase="${name}"]`);
const shown=(page,id,box='posts')=>dom(page,`#${box} [data-post-id="${id}"]`);
const alive=page=>phase(page,'live');
async function openChat(page,origin) {
  const entry=await page.goto(origin,{waitUntil:'domcontentloaded'});
  assert.equal(await page.evaluate(()=>navigator.onLine),true,'Chromium reports offline in the sealed network namespace');
  await alive(page);
  return entry;
}
const choice=(page,name)=>page.getByRole('button',{name,exact:true});
const dialog=page=>page.getByRole('dialog');
async function messageActions(page,row) {
  await choice(row,'Message actions').press('Enter');return page.getByRole('dialog',{name:'Message actions'});
}
const answered=(page,id)=>dom(page,`#posts [data-post-id="${id}"]:not(:has(.opts))`);
async function askedPost(wire,id) {
  const asked=await wire.frames.next(f=>f.kind==='channel.posted'&&f.body.decision?.decision_id===id&&f.body.decision.step==='asked');
  return `m${asked.seq}`;
}

// All normal frames traverse Chromium's native connection to the real bridge.
// Fault cases only withhold a particular frame or end the current test link.
async function traceSocket(page) {
  const frames=journal();let link=0, prior=0, drop, withoutProof, hold, pause, idleNext=false, current;
  await page.routeWebSocket('**/ws',route=>{
    const id=++link, server=route.connectToServer(), idle=idleNext;
    idleNext=false;let droppedId, ended=false, lastList=-1;
    route.onMessage(raw=>{
      const f=JSON.parse(String(raw));frames.add({id,f,dir:'send'});
      if(f.type==='watch')prior=f.cursor;
      if(f.type==='connect') {
        if(idle)return;
        if(hold){void hold.promise.then(()=>server.send(raw));return;}
      }
      if(f.method==='channel.post'&&f.params.body===drop) {droppedId=f.id;withoutProof=f.params.client_key;}
      if(f.method==='channel.list') lastList=frames.rows.length-1;
      if(pause&&!pause.request&&lastList>=pause.from&&f.method==='channel.history'&&f.params.channel===channel) pause.request=f;
      server.send(raw);
    });
    server.onMessage(raw=>{
      if(ended)return;
      const f=JSON.parse(String(raw));
      if(f.id&&f.id===droppedId&&f.result){
        const cursor=prior;drop=undefined;ended=true;cut(false);frames.add({id,f,dir:'dropped',cursor});return;
      }
      // The replay case loses both exact proofs, not just the receipt.
      if(withoutProof&&f.kind==='channel.posted'&&f.body?.client_key===withoutProof) return;
      if(f.type==='event')prior=Math.max(prior,f.seq);
      frames.add({id,f,dir:'recv'});
      if(pause?.request?.id===f.id&&f.type==='response') {
        const held=pause;pause=undefined;held.arrived.resolve(f);void held.release.promise.then(()=>route.send(raw));return;
      }
      route.send(raw);
    });
    server.onClose((code,reason)=>{
      frames.add({id,dir:'close',code,reason,idle});
      void route.close({code:code===1006||code===1005?undefined:code,reason});
    });
    function cut(idleCut) {
      ended=true;idleNext=idleCut;
      if(!idleCut)hold=Promise.withResolvers();
      void route.close({code:1011,reason:'fixture disconnect'});
      void server.close({code:1000});
    }
    current={cut};
  });
  return {frames,dropPost(body){drop=body;},cut(idle=false){current.cut(idle);},release(){const ready=hold;hold=undefined;ready.resolve();},
    holdHistory(from){const next={from,arrived:Promise.withResolvers(),release:Promise.withResolvers()};pause=next;return next;},
    sent(method,from=0){return frames.rows.slice(from).filter(r=>r.dir==='send'&&r.f.method===method).map(r=>r.f);},
    reply(request,from=0){return frames.next(r=>r.dir==='recv'&&r.f.type==='response'&&r.f.id===request.id,from);}};
}

async function seed(rig,wire) {
  const {seq}=await wire.rpc('channel.list');wire.watch(seq);
  const dm=(seat,to,body)=>rig.json(seat,'post','--to',to,'--body',body);
  dm('chief','owner','Chief fixture direct');
  const {channel:direct,post_id:directRoot}=dm('lead','owner','Lead fixture direct');
  const firstReply=(await wire.rpc('channel.post',{reply_to:directRoot,body:'First real direct reply'})).post_id;
  const nextRoot=(await wire.rpc('channel.post',{channel:direct,body:'Interleaved real direct root'})).post_id;
  const lastReply=(await wire.rpc('channel.post',{reply_to:directRoot,body:'Second real direct reply'})).post_id;
  const roots=await wire.rpc('channel.history',{channel:direct});
  const firstThread=await wire.rpc('channel.history',{channel:direct,thread:directRoot,limit:2});
  const nextThread=await wire.rpc('channel.history',{channel:direct,thread:directRoot,after:firstReply,limit:2});
  assert.deepEqual(roots.posts.map(p=>p.id),[nextRoot,directRoot]);
  assert.deepEqual(firstThread.posts.map(p=>p.id),[directRoot,firstReply]);assert.equal(firstThread.more,true);
  assert.deepEqual(nextThread.posts.map(p=>p.id),[lastReply]);assert.equal(nextThread.posts[0].thread,directRoot);
  assert.equal(nextThread.more,false);
  console.log('real direct history:',JSON.stringify({roots:roots.posts.map(p=>p.id),first:firstThread.posts.map(p=>p.id),after:firstReply,next:nextThread.posts.map(p=>p.id)}));
  const ro=dm('worker','demo/lead','Read-only fixture direct').channel;
  rig.json(null,'agent','down','demo/chief');
  const wake=dm(null,'demo/chief','A notice for a down chief').woke[0].message_id;
  const notice=await wire.frames.next(f=>f.kind==='msg.sent'&&f.body.to==='owner'&&f.body.delivery_notice?.source_message_id===wake);
  const root=(await wire.rpc('channel.post',{channel,body:'An older real thread root'})).post_id;
  const replies=[];
  for(let i=0;i<51;i++) replies.push((await wire.rpc('channel.post',{reply_to:root,body:`Seed reply ${i}`})).post_id);
  for(let i=0;i<51;i++) await wire.rpc('channel.post',{channel,body:`Seed root ${i}`});
  const ask=(title,...extra)=>rig.json('worker','decisions','request','--kind','plan','--title',title,
    '--option','Keep this','--option','Try that','--may-be-undone','true','--changes-intent','true',...extra).decision_id;
  rig.cli(null,'away');const p=ask(provisional,'--recommended','Keep this');
  await wire.frames.next(f=>f.kind==='decision.taken_provisionally'&&f.body.decision_id===p);
  rig.cli(null,'back');const d=ask(pending);
  const [provisionalPost,pendingPost]=await Promise.all([askedPost(wire,p),askedPost(wire,d)]);
  const first=await wire.rpc('decision.list',{limit:1});assert.equal(first.next_after,p);
  const second=await wire.rpc('decision.list',{limit:1,after:p});assert.equal(second.next_after,null);
  assert.equal(second.decisions[0].id,d);
  const questions=first.decisions.concat(second.decisions);
  assert.deepEqual(questions.map(q=>[q.channel,q.post_id]),[[channel,provisionalPost],[channel,pendingPost]]);
  console.log('real decision projection:',JSON.stringify(questions.map(({id,post_id,channel})=>({id,post_id,channel}))));
  const tagged=rig.json('worker','post','--channel',channel,'--body',tag,'--attach','fixture/summary.txt');
  assert.deepEqual(tagged.mentions,['owner']);
  const {channels}=await wire.rpc('channel.list'), unread=channels.find(c=>c.id===channel).unread;
  assert.ok(unread>0);
  return {ro,system:`m${notice.seq}`,root,replies,tagged:tagged.post_id,d,p,ask,provisionalPost,pendingPost,unread,
    direct,directRoot,directOrder:[directRoot,nextRoot]};
}

async function assertShellPolicy(response,origin) {
  const policy=`frame-ancestors 'none'; frame-src ${origin}/dashboard/pages/`;
  const fields=(await response.headersArray()).filter(h=>h.name.toLowerCase()==='content-security-policy').map(h=>h.value);
  assert.equal(response.status(),200);
  assert.deepEqual(fields,[policy]);
  return policy;
}

async function checkFrameDenial(browser,shell) {
  // Isolate the intentional second origin from the app's no-external-requests check.
  const context=await browser.newContext({serviceWorkers:'block'});
  const fixture=createServer((_,res)=>res.writeHead(200,{'content-type':'text/html'}).end(
    `<!doctype html><title>Framing policy check</title><iframe title="Shell" src="${shell}"></iframe>`));
  try {
    const parent=await context.newPage();
    await assertShellPolicy(await parent.goto(shell),new URL(shell).origin);
    const ready=once(fixture,'listening');fixture.listen(0,'127.0.0.1');await ready;
    const [blocked]=await Promise.all([
      parent.waitForEvent('requestfailed',req=>req.isNavigationRequest()&&req.url()===shell&&req.frame()!==parent.mainFrame()),
      parent.goto(`http://127.0.0.1:${fixture.address().port}/`),
    ]);
    assert.match(blocked.failure()?.errorText??'',/ERR_BLOCKED_BY_RESPONSE/);
  } finally {
    try {await context.close();} finally {await new Promise(done=>fixture.close(done));}
  }
}

async function assetChecks(page,entry) {
  const headers=await entry.allHeaders();
  assert.equal(entry.status(),200);assert.match(headers['content-type'],/^text\/html/);
  assert.equal(headers['cache-control'],'no-store');assert.equal(headers['x-content-type-options'],'nosniff');
  const assets=await page.evaluate(async()=>{
    await document.fonts.ready;
    // ready fires only when the real bridge's worker has installed its static shell.
    const {active}=await navigator.serviceWorker.ready;
    const refs=[document.querySelector('script[type=module]').src,document.querySelector('link[rel=stylesheet]').href,
      performance.getEntriesByType('resource').find(r=>r.name.endsWith('.woff2')).name,
      document.querySelector('link[rel=manifest]').href,active.scriptURL];
    return Promise.all(refs.map(async url=>{
      const r=await fetch(url,{cache:'no-store'});
      return [r.status,r.headers.get('content-type'),r.headers.get('cache-control'),r.headers.get('x-content-type-options')];
    }));
  });
  const types=[/^text\/javascript/,/^text\/css/,/^font\/woff2/,/^application\/json/,/^text\/javascript/];
  for(const [i,[status,mime,cache,guard]] of assets.entries()) {
    const type=types[i];
    assert.equal(status,200);assert.match(mime,type);assert.equal(cache,'no-store');assert.equal(guard,'nosniff');
  }
  console.log('real static: HTML/JS/CSS/WOFF2/manifest/worker headers; worker active');
}

async function screenshot(page,width,height) {
  await page.setViewportSize({width,height});
  const layout=await page.evaluate(async()=>{
    await document.fonts.ready;await new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r)));
    return [...document.querySelectorAll('#app > .pane')].filter(el=>el.getBoundingClientRect().width).length;
  });
  assert.equal(layout,{412:1,840:2,1897:3}[width]);
  const dir=process.env.ATM_CHAT_TEST_SHOTS;
  if(dir){mkdirSync(dir,{recursive:true});await page.screenshot({path:join(dir,`real-${width}.png`)});}
}

async function realGestures(page,cdp,trace,tagged) {
  const pane=()=>page.locator('#app').getAttribute('data-pane');
  const focus=async(move=false)=>page.evaluate(async move=>{
    const log=document.getElementById('channel-log'), row=log.querySelectorAll('article').item(12);
    await document.fonts.ready;
    const offset=()=>row.getBoundingClientRect().top-log.getBoundingClientRect().top;
    if(move) log.scrollTop+=offset()+15;
    return [row.dataset.postId,offset()];
  },move);
  // Set the anchor while the channel and the thread are both visible.
  await page.setViewportSize({width:1897,height:1100});
  await draft(page).fill('Real draft across Back and pull');
  await draft(page).evaluate(el=>el.setSelectionRange(2,9));
  await focus(true);
  await page.setViewportSize(viewport);await page.goBack();
  assert.equal(await pane(),'channel');
  const anchor=await focus(true);
  await page.goForward();assert.equal(await pane(),'thread');
  await page.goBack();assert.equal(await pane(),'channel');
  const [id,offset]=await focus();assert.equal(id,anchor[0]);assert.ok(Math.abs(offset-anchor[1])<=2);
  assert.equal(await draft(page).inputValue(),'Real draft across Back and pull');
  assert.deepEqual(await draft(page).evaluate(el=>[el.selectionStart,el.selectionEnd]),[2,9]);
  const dir=process.env.ATM_CHAT_TEST_SHOTS;
  if(dir){mkdirSync(dir,{recursive:true});await page.screenshot({path:join(dir,'real-412-back.png')});}
  await page.goForward();await page.setViewportSize({width:1897,height:1100});
  assert.equal(await page.locator('#channel-log').isVisible(),true);
  await page.goBack();assert.equal(await pane(),'channel');
  assert.equal(await page.locator('#app').getAttribute('data-thread'),'false');
  const log=page.locator('#channel-log');
  await log.evaluate(el=>{
    const width=el.clientWidth;
    window.channelResized=new Promise(resolve=>{
      const observer=new ResizeObserver(()=>{if(el.clientWidth!==width){observer.disconnect();resolve();}});
      observer.observe(el);
    });
  });
  await page.setViewportSize(viewport);
  // Layout first: the app's resize observer restores the old anchor at the new width.
  await page.evaluate(()=>window.channelResized);
  await log.evaluate(async el=>{
    if(!el.scrollTop) return;
    const atTop=new Promise(resolve=>el.addEventListener('scroll',resolve,{once:true}));
    el.scrollTop=0;await atTop;
  });
  assert.equal(await log.evaluate(el=>el.scrollTop),0,'a real pull starts at the top after resize');
  const {x,y,width}=await log.boundingBox(), mark=trace.frames.rows.length, url=page.url();
  let documents=0;const record=req=>{if(req.resourceType()==='document') documents++;};page.on('request',record);
  // Back can still have a history read in flight; hold only a pull-era refresh.
  const held=trace.holdHistory(mark);
  await touchDrag(cdp,x+width/2,y+70,0,104);
  await dom(page,'#connection-label','Refreshing…');
  const result=await held.arrived.promise;
  assert.ok(result.result);assert.equal(result.id,held.request.id);assert.equal(result.result.channel,channel);
  const list=trace.sent('channel.list',mark).at(0);assert.ok(list);assert.ok((await trace.reply(list,mark)).f.result);
  held.release.resolve();await dom(page,'#connection-label','Live');
  assert.equal(await draft(page).inputValue(),'Real draft across Back and pull');
  assert.equal(await post(page,tagged).count(),1);
  assert.equal(page.url(),url);assert.equal(documents,0);page.off('request',record);
  for(const method of ['channel.post','decision.resolve','decision.withdraw']) assert.deepEqual(trace.sent(method,mark),[]);
  await page.goForward();assert.equal(await pane(),'thread');
  console.log('real gestures: native thread-first Back at 412 and 1897, draft/caret and anchor, touch pull over private bridge');
}

async function chat(page,rig,wire,trace,s,cdp) {
  const {root,replies,tagged,d,p,pendingPost,provisionalPost,ro,system,direct,directRoot,directOrder}=s;
  const entry=await openChat(page,rig.origin);
  const meter=page.locator(`#channels [data-channel="${direct}"] .ring`);
  assert.equal(await meter.count(),1,'real lead row has a context ring');
  const {f:sample}=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='org.tree');
  assert.deepEqual(sample.params,{});
  const {f:tree}=await trace.reply(sample);
  const seats=tree.result.projects.find(p=>p.id==='demo')?.seats;
  assert.deepEqual(seats?.map(s=>[s.agent_id,s.context_percentage]),[['demo/chief',null],['demo/lead',null],['demo/worker',null]]);
  assert.equal(trace.sent('org.tree').length,1);
  const firstWatch=trace.frames.rows.findIndex(r=>r.dir==='send'&&r.f.type==='watch');
  assert.ok(firstWatch>=0&&firstWatch<trace.frames.rows.findIndex(r=>r.f===sample));
  await page.getByRole('button',{name:/^demo lead Context unavailable/}).waitFor();
  assert.equal(await meter.locator('circle').last().getAttribute('stroke-dasharray'),'0 100');
  console.log('real context rings: one post-watch org.tree read; three inert seats report null and render as unavailable');
  assert.equal(await page.locator('#channels h2').count(),0);
  const oracle=(await wire.rpc('channel.list')).channels.filter(c=>c.members.some(m=>m.address==='owner')&&(c.kind==='project'||c.last_post));
  oracle.sort((a,b)=>b.activity_seq-a.activity_seq||a.id.localeCompare(b.id));
  assert.deepEqual(await page.locator('#channels button[data-channel]:visible').evaluateAll(rows=>rows.map(row=>row.dataset.channel)),oracle.map(c=>c.id));
  assert.equal(trace.sent('channel.seen').length,0,'home has no visible log');
  assert.equal(await page.getByRole('heading',{name:/Needs you/}).count(),0);
  assert.equal(await page.locator('#channels [data-channel="demo"] .badge').textContent(),String(s.unread));
  await assetChecks(page,entry);await screenshot(page,412,915);
  const select=id=>page.locator(`#channels [data-channel="${id}"]`).click();
  assert.equal(await page.locator(`#channels [data-channel="${ro}"]`).isVisible(),false);
  await page.getByText('Behind the scenes · #demo',{exact:true}).tap();
  await select(ro);await dom(page,'#posts .body','Read-only fixture direct');
  await dom(page,'#channel-readonly:not([hidden])');assert.equal(await draft(page).isVisible(),false);
  await page.locator('#home-back').click();
  await select('owner+system');await shown(page,system);
  await page.locator('#home-back').click();
  const at=trace.frames.rows.length;
  await select(direct);
  await shown(page,directRoot);
  const readDirect=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.seen'&&r.f.params.channel===direct,at);
  await trace.reply(readDirect.f,at);
  assert.deepEqual(await page.locator('#posts article').evaluateAll(rows=>rows.map(r=>r.dataset.postId)),directOrder,'unshared replies stay out of the main DM');
  assert.equal(readDirect.f.params.through,directOrder.at(-1));
  assert.equal(await page.locator('#posts .quote').count(),0);
  assert.equal(await page.locator('#thread-form').isVisible(),false);
  const replyOnly=(await wire.rpc('channel.post',{reply_to:directRoot,body:'A real reply-only update'})).post_id;
  await post(page,directRoot).getByRole('button',{name:/^3 replies/}).click();
  await shown(page,replyOnly,'replies');assert.equal(await post(page,replyOnly).count(),0);
  await page.locator('#thread-back').click();
  const directBody='A normal direct conversation post', directAt=trace.frames.rows.length;
  await draft(page).fill(directBody);await draft(page).press('Enter');
  assert.equal(await draft(page).inputValue(),`${directBody}\n`);
  assert.equal(trace.sent('channel.post',directAt).length,0,'touch Return does not submit');
  const directNote=await submit(page,trace,`${directBody}\n`);
  assert.equal(directNote.request.params.channel,direct);assert.equal(directNote.request.params.reply_to,undefined);
  assert.equal(directNote.result.thread,null);await shown(page,directNote.result.post_id);
  const ownerPost=post(page,directNote.result.post_id);
  const ownerActions=await messageActions(page,ownerPost);
  for(const [method,label] of [['channel.edit','Edit'],['channel.remove','Remove'],['channel.react','Thumbs up']]) if(!wire.connected.methods.includes(method)) {
    assert.equal(await choice(ownerActions,label).count(),0,`old daemon must not expose ${label}`);
    assert.equal(trace.sent(method).length,0);
  }
  await page.keyboard.press('Escape');
  await page.locator('#home-back').click();
  assert.equal(trace.sent('channel.seen').some(f=>f.params.channel===channel),false,'hidden project log is not read');
  await select(channel);await shown(page,tagged);
  assert.deepEqual(await post(page,tagged).locator('.mention').allTextContents(),['@owner']);
  assert.equal(await post(page,tagged).locator('.files').textContent(),'summary.txt');
  assert.equal(await post(page,tagged).locator('.body').textContent(),tag);
  assert.equal(await post(page,tagged).locator('b').count(),0);
  const read=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.seen'&&r.f.params.channel===channel&&r.f.params.through===tagged);
  assert.equal((await trace.reply(read.f)).f.result.through,tagged);
  const list=await wire.rpc('channel.list');assert.equal(list.channels.find(c=>c.id===channel).seen_through,tagged);
  assert.equal(list.channels.find(c=>c.id===channel).unread,0);
  const older=await wire.rpc('channel.history',{channel,limit:50});assert.ok(older.more);
  const start=trace.frames.rows.length;
  await page.locator('#older').click();await shown(page,root);
  assert.ok(trace.sent('channel.history',start).some(f=>f.params.before===older.posts.at(-1).id));
  const first=await wire.rpc('channel.history',{channel,thread:root,limit:50});
  assert.equal(first.more,true);assert.equal(first.posts[0].id,root);
  assert.deepEqual(first.posts.slice(1).map(x=>x.id),replies.slice(0,49));
  const after=await wire.rpc('channel.history',{channel,thread:root,after:first.posts.at(-1).id});
  assert.deepEqual(after.posts.map(x=>x.id),replies.slice(49));assert.equal(after.more,false);
  await post(page,root).getByRole('button',{name:/^51 replies/}).tap();
  await shown(page,replies.at(-1),'replies');assert.equal(await post(page,root,'replies').count(),1);
  await realGestures(page,cdp,trace,tagged);
  const reply=await submit(page,trace,'A browser thread reply','thread');
  assert.equal(reply.request.params.reply_to,root);assert.equal(reply.result.thread,root);
  await shown(page,reply.result.post_id,'replies');
  assert.ok((await wire.rpc('decision.list')).decisions.some(row=>row.id===d),'ordinary reply must not resolve a decision');
  console.log('real chat: ordinary thread reply committed without resolving a decision');
  await screenshot(page,840,900);await screenshot(page,1897,1100);
  await page.setViewportSize(viewport);await page.locator('#thread-back').click();
  const note=await submit(page,trace,'A browser top-level post');
  assert.equal(note.request.params.channel,channel);assert.equal(note.result.thread,null);await shown(page,note.result.post_id);
  await page.locator('#home-back').click();await dom(page,'#app[data-pane=home]');
  console.log('real chat: ordinary top-level post committed, returned Home');
  await decisionNotice(page,d);
  await dom(page,`#posts [data-post-id="${pendingPost}"][data-focus=true]`);
  assert.equal(await post(page,pendingPost).locator('.tag').textContent(),'Question');
  await page.goBack();await dom(page,'#app[data-pane=home]');
  console.log('real chat: native Back from linked notification',pendingPost);
  await select(channel);
  await dom(page,`#posts [data-post-id="${provisionalPost}"] .opts`);
  assert.deepEqual(await post(page,provisionalPost).locator('.opts button').allTextContents(),['Keep Keep this','Overrule: Try that']);
  for(const [id,question,option,button] of [[d,pendingPost,'Try that','Try that'],[p,provisionalPost,'Keep this','Keep Keep this']]) {
    await choice(post(page,question),button).click();
    const resolved=await wire.frames.next(f=>f.kind==='decision.resolved'&&f.body.decision_id===id);
    assert.equal(resolved.body.option,option);await answered(page,question);
    // A U8 reply follows the receipt; its Watch event invalidates any preflight
    // already in flight. Wait for the browser's subsequent list before the next answer.
    const step=await trace.frames.next(r=>r.dir==='recv'&&r.f.kind==='channel.posted'&&
      r.f.body.decision?.decision_id===id&&r.f.body.decision.step==='resolved');
    const after=trace.frames.rows.indexOf(step)+1;
    const listed=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='decision.list',after);
    const {f}=await trace.reply(listed.f,after);
    assert.ok(f.result.decisions.every(q=>q.id!==id));
    console.log('real chat: confirmed option',id,option);
  }
  rig.cli(null,'away');const toOverrule=s.ask('Reverse provisional work?','--recommended','Keep this');
  await wire.frames.next(f=>f.kind==='decision.taken_provisionally'&&f.body.decision_id===toOverrule);
  const task=rig.json(null,'task','create','Redo fixture','--project','demo','--measure','{"kind":"owner"}','--rests-on',toOverrule).task_id;
  rig.json(null,'task','assign',task,'demo/worker');
  assert.equal(rig.json(null,'task','get',task).task.state,'assigned');
  rig.cli(null,'back');const toWithdraw=s.ask('Withdraw this real decision?');
  const [overrulePost,withdrawPost]=await Promise.all([askedPost(wire,toOverrule),askedPost(wire,toWithdraw)]);
  const from=trace.frames.rows.length;
  await choice(post(page,overrulePost),'Overrule: Try that').click();
  assert.match(await dialog(page).innerText(),/The work done on Keep this is reopened and its owner is told\./);
  await choice(dialog(page),'Confirm overrule').click();
  const overrule=(await trace.frames.next(r=>r.dir==='send'&&r.f.method==='decision.resolve',from)).f;
  assert.deepEqual(overrule.params,{id:toOverrule,option:'Try that'});
  assert.equal((await trace.reply(overrule,from)).f.result.decision.status,'overruled');
  const fact=await wire.frames.next(f=>f.kind==='decision.overruled'&&f.body.decision_id===toOverrule);
  assert.deepEqual(fact.body.redo_tasks,[task]);
  console.log('real decisions: overrule committed',JSON.stringify({decision:toOverrule,task}));
  const reopened=rig.json(null,'task','get',task).task;
  assert.equal(reopened.state,'open'); assert.equal(reopened.agent_id,null);
  for(const to of ['owner','demo/worker']) await wire.frames.next(f=>f.kind==='msg.sent'&&f.body.to===to&&
    f.body.body.startsWith(`Task ${task} needs redo after decision ${toOverrule} was overruled: Try that`));
  await answered(page,overrulePost);
  await choice(post(page,withdrawPost),'Withdraw').click();
  await dialog(page).getByLabel('Reason (optional)').fill('Fixture is stale');
  await choice(dialog(page),'Confirm withdrawal').click();
  const withdrawal=(await trace.frames.next(r=>r.dir==='send'&&r.f.method==='decision.withdraw',from)).f;
  assert.deepEqual(withdrawal.params,{id:toWithdraw,reason:'Fixture is stale'});
  const closed=(await trace.reply(withdrawal,from)).f.result;
  assert.equal(closed.decision.status,'withdrawn');
  assert.deepEqual(closed.decision.withdrawal,{decision_id:toWithdraw,by:'owner',reason:'Fixture is stale'});
  await wire.frames.next(f=>f.kind==='decision.withdrawn'&&f.body.decision_id===toWithdraw);
  await answered(page,withdrawPost);
  assert.deepEqual(trace.sent('decision.resolve').map(f=>f.params),[{id:d,option:'Try that'},{id:p,option:'Keep this'},{id:toOverrule,option:'Try that'}]);
  assert.deepEqual((await wire.rpc('decision.list',{statuses:['pending','taken_provisionally']})).decisions,[]);
  console.log('real chat: history, inline answer and keep, withdraw, overrule with committed redo and both notices');
}

async function submit(page,trace,body,kind='channel') {
  const at=trace.frames.rows.length;
  if(await draft(page,kind).inputValue()!==body) await draft(page,kind).fill(body);
  await send(page,kind).click();
  const {f:request}=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.post'&&r.f.params.body===body,at);
  assert.ok(request.params.client_key);
  const {f:answer}=await trace.reply(request,at);assert.ok(answer.result,JSON.stringify(answer));
  return {request,result:answer.result};
}

async function reconnect(page,rig,wire,trace) {
  const body='The first receipt is deliberately dropped', at=trace.frames.rows.length;
  trace.dropPost(body);await draft(page).fill(body);await send(page).click();
  const lost=await trace.frames.next(r=>r.dir==='dropped',at);
  await phase(page,'reconnecting');
  assert.equal(await draft(page).inputValue(),'','the outbox has accepted the text locally');
  const sameBody=(await wire.rpc('channel.post',{channel,body,client_key:'fixture-other-owner-send'})).post_id;
  const short=rig.json('worker','post','--channel',channel,'--body','Seat post in short gap @owner').post_id;
  trace.release();
  const watch=await trace.frames.next(r=>r.dir==='send'&&r.id>lost.id&&r.f.type==='watch',at);
  assert.equal(watch.f.cursor,lost.cursor);assert.deepEqual(watch.f.topics,topics);
  const retry=await trace.frames.next(r=>r.dir==='send'&&r.id>lost.id&&r.f.method==='channel.post'&&r.f.params.body===body,at);
  const first=trace.sent('channel.post',at).find(f=>f.id===lost.f.id);
  assert.deepEqual(retry.f.params,first.params);
  const {f:answer}=await trace.reply(retry.f,trace.frames.rows.indexOf(retry));
  const committed=lost.f.result.post_id;
  assert.equal(answer.result.post_id,committed);assert.notEqual(sameBody,committed);
  await alive(page);await shown(page,short);await shown(page,committed);await shown(page,sameBody);
  assert.deepEqual(await page.locator('#posts .msg').filter({hasText:body}).evaluateAll(rows=>rows.map(row=>row.dataset.postId)),[committed,sameBody]);
  const rows=(await wire.rpc('channel.history',{channel,limit:10})).posts;
  assert.deepEqual(rows.filter(p=>p.body===body).map(p=>p.id).sort(),[committed,sameBody].sort());
  const from=trace.frames.rows.length;trace.cut();await phase(page,'reconnecting');
  const ids=[];
  for(let i=0;i<53;i++) ids.push((await wire.rpc('channel.post',{channel,body:`Long-gap post ${i}`})).post_id);
  trace.release();await alive(page);await shown(page,ids[0]);await shown(page,ids.at(-1));
  const displayed=await page.locator('#posts [data-post-id]').evaluateAll(nodes=>nodes.map(el=>el.dataset.postId));
  assert.deepEqual(displayed.filter(id=>ids.includes(id)),ids);
  assert.ok(trace.sent('channel.history',from).some(f=>f.params.after===short));
  assert.ok(trace.sent('channel.history',from).some(f=>ids.includes(f.params.before)));
  console.log('real reconnect: automatic same-key retry, two distinct same-body rows, Watch cursor and paged catch-up');
}

async function mentionsFlow(page,rig,trace,direct) {
  const input=draft(page), menu=kind=>page.locator(`#${kind}-form`).getByRole('listbox',{name:'Mention a seat'});
  const at=trace.frames.rows.length, shot=async name=>{
    const dir=process.env.ATM_CHAT_TEST_SHOTS;
    if(dir){mkdirSync(dir,{recursive:true});await page.screenshot({path:join(dir,`${name}.png`)});}
  };
  await input.fill('');await input.pressSequentially('@');
  assert.ok(await menu('channel').isVisible(),'typing @ opens the channel picker');
  assert.equal(await menu('channel').getByRole('option',{selected:true}).innerText(),'@demo/lead');
  assert.ok(await input.evaluate(el=>el.dispatchEvent(new KeyboardEvent('keydown',
    {key:'Enter',bubbles:true,cancelable:true,isComposing:true}))), 'IME Enter stays native');
  await input.press('Escape');assert.equal(await menu('channel').isVisible(),false);
  const flagged=rig.json('worker','post','--channel',channel,'--body','Please check this @owner').post_id;
  await shown(page,flagged);assert.equal(await menu('channel').isVisible(),false,'Escape survives a repaint');

  await input.fill('');await input.pressSequentially('@');await input.press('ArrowDown');
  assert.equal(await menu('channel').getByRole('option',{selected:true}).innerText(),'@demo/worker');
  await shot('mentions-picker');await input.press('Enter');
  assert.equal(await input.inputValue(),'@demo/worker ');
  assert.ok(await input.evaluate(el=>el===document.activeElement));
  assert.equal(trace.sent('channel.post',at).length,0,'Enter selects, not sends');
  const body='@demo/worker @demo/chief @ghost';
  await input.pressSequentially('@demo/chief @ghost');
  const {result}=await submit(page,trace,body);await shown(page,result.post_id);
  const line='Woken: demo/worker · Unavailable: demo/chief · Unresolved: @ghost';
  await dom(page,'#channel-form [role=status]',line);await shot('mentions-result');
  assert.equal(trace.sent('channel.post',at).length,1);
  assert.ok(await post(page,flagged).evaluate(el=>el.classList.contains('msg--mentioned')));

  const sentRow=post(page,result.post_id);
  await choice(await messageActions(page,sentRow),'Reply in thread').tap();
  assert.equal(await page.locator('#channel-form [role=status]').textContent(),'');
  const reply=draft(page,'thread');await reply.pressSequentially('@');
  await menu('thread').getByRole('option',{name:'@demo/lead',exact:true}).tap();
  assert.equal(await reply.inputValue(),'@demo/lead ');
  assert.ok(await reply.evaluate(el=>el===document.activeElement));
  assert.equal(trace.sent('channel.post',at).length,1,'tap inserts a mention without posting');
  await submit(page,trace,'@demo/lead ','thread');await dom(page,'#thread-form [role=status]','Woken: demo/lead');
  assert.equal(trace.sent('channel.post',at).length,2);

  const dm=body=>rig.json('lead','post','--to','owner','--body',body).post_id;
  const plain=dm('Ordinary DM'), code=dm('Literal `@owner`'), mentioned=dm('DM to @owner');
  await page.locator('#thread-back').click();await page.locator('#home-back').click();
  await page.locator(`#channels [data-channel="${direct}"]`).click();await shown(page,mentioned);
  for(const [id,highlight] of [[plain,false],[code,false],[mentioned,true]])
    assert.equal(await post(page,id).evaluate(el=>el.classList.contains('msg--mentioned')),highlight);
  await page.locator('#home-back').click();await page.locator(`#channels [data-channel="${channel}"]`).click();
  console.log('real mentions: keyboard and touch, wake/down/unknown receipt, only resolved incoming owner tags highlighted');
}

async function diagnostics(page,rig,trace) {
  const at=trace.frames.rows.length;trace.cut(true);
  await phase(page,'reconnecting');
  const close=await trace.frames.next(r=>r.dir==='close'&&r.idle,at);
  // With no Connect, the bridge deadline races atmd's first read deadline.
  // The paused-clock bridge test pins 1001 when the Unix peer stays open.
  assert.ok((close.code===1001&&close.reason==='idle timeout')||
    (close.code===1011&&close.reason==='daemon disconnected'),
    `withheld Connect: unexpected close ${close.code} (${close.reason})`);
  await alive(page);
  const probe=(path,method='GET',identity)=>page.evaluate(async([url,method,identity])=>{
    const headers=identity?{'Tailscale-User-Login':identity}:{};
    const r=await fetch(url,{method,headers,cache:'no-store'});
    return [r.status,await r.json(),r.headers.get('cache-control')];
  },[path,method,identity]);
  assert.deepEqual(await probe('/health','GET','ignored-client-login'),[200,{bridge:'ok',daemon:'up',protocol:'1.1'},'no-store']);
  await rig.stopDaemon();await phase(page,'daemon-down');
  assert.deepEqual(await probe('/health'),[200,{bridge:'ok',daemon:'down',protocol:'1.1'},'no-store']);
  assert.match(await page.locator('#connection-banner').innerText(),/atm isn't running/);
  await rig.stopBridge();await phase(page,'unreachable');
  assert.match(await page.locator('#connection-banner').innerText(),/Can't reach/);
  await rig.startDaemon();await rig.startBridge('https://127.0.0.1');
  await phase(page,'origin');assert.deepEqual(await probe('/ws','POST'),[403,{error:'origin'},'no-store']);
  rig.setLogin('fixture-denied');await phase(page,'identity');
  assert.equal(await page.locator('#connection-label').textContent(),'Not allowed');
  assert.deepEqual(await probe('/health','GET',rig.login),[403,{error:'identity'},'no-store']);
  assert.deepEqual(await probe('/ws','POST'),[403,{error:'identity'},'no-store']);
  assert.equal(await page.locator('#posts article').count(),0);assert.equal(await page.evaluate(()=>localStorage.length),0);
  console.log(`real diagnostics: withheld Connect closed ${close.code} (${close.reason}) and recovered; daemon down, bridge down, Origin mismatch, identity refusal`);
}

async function desktopReturn(browser,rig,external,errors) {
  const context=await browser.newContext({viewport:{width:1897,height:1100}});
  try {
    context.on('request',request=>{if(new URL(request.url()).origin!==rig.origin)external.push(request.url());});
    const page=await context.newPage();page.on('pageerror',error=>errors.push(error.message));
    const trace=await traceSocket(page);
    await openChat(page,rig.origin);
    await page.locator(`#channels [data-channel="${channel}"]`).click();
    assert.equal(await page.evaluate(()=>navigator.maxTouchPoints),0);
    const at=trace.frames.rows.length, body='A desktop Return through the real bridge';
    await draft(page).fill(body);await draft(page).press('Enter');
    assert.notEqual(await draft(page).inputValue(),`${body}\n`);
    const {f:request}=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.post'&&r.f.params.body===body,at);
    assert.equal(request.params.channel,channel);assert.ok(request.params.client_key);
    const {f:answer}=await trace.reply(request,at);assert.ok(answer.result,JSON.stringify(answer));
    await shown(page,answer.result.post_id);await dom(page,'#channel-form textarea:not([readonly])');
    assert.equal(await draft(page).inputValue(),'');
    assert.equal(trace.sent('channel.post',at).length,1);
    console.log('real composer: one desktop Return, matching receipt and canonical row');
  } finally {await context.close();}
}

// Focused contract used with old and new asset bundles/binaries in the same seal.
export async function sharedReplySmoke(binaries,{daemon,app}) {
  const rig=await realRig(binaries);let browser;
  try {
    const wire=await rig.wire();
    const main={channel,limit:1,include_shared_replies:true};
    if(daemon) await wire.rpc('channel.history',main);
    else {
      await assert.rejects(wire.rpc('channel.history',main),/"code":"invalid_params".*unknown field `include_shared_replies`/);
      console.log('old daemon: strict read-only probe refused with invalid_params');
    }
    const make=(body,target={channel})=>wire.rpc('channel.post',{body,tags:['worker'],...target});
    const distant=(await make('An older root that is outside the loaded page')).post_id;
    const root=(await make('Plan the release in this thread')).post_id;
    const first=(await make('The first thread reply',{reply_to:root})).post_id;
    const {chromium}=await import(pathToFileURL(process.env.ATM_CHAT_TEST_PLAYWRIGHT));
    browser=await chromium.launch({args:['--disable-background-networking','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      `--ignore-certificate-errors-spki-list=${rig.certificatePin}`]});
    const errors=[];
    const visit=async()=>{
      const context=await browser.newContext({viewport,deviceScaleFactor:1,hasTouch:true});
      const page=await context.newPage(), trace=await traceSocket(page);
      page.on('pageerror',e=>errors.push(e.message));
      await openChat(page,rig.origin);
      await page.locator(`#channels [data-channel="${channel}"]`).click();
      return {page,trace};
    };
    const {page,trace}=await visit();
    const checkbox=page.getByRole('checkbox',{name:'Also send to chat'});
    assert.equal(await checkbox.count(),0,'not in the main composer');
    await post(page,root).getByRole('button',{name:/^1 reply/}).click();await shown(page,first,'replies');
    const enabled=daemon&&app;
    assert.equal(await checkbox.count(),Number(enabled),'thread checkbox matches both versions');
    const dir=process.env.ATM_CHAT_TEST_SHOTS;
    const image=async name=>{if(dir){mkdirSync(dir,{recursive:true});await page.screenshot({path:join(dir,`${name}.png`)});}};
    const body='The release notes are ready. @worker';
    await draft(page,'thread').fill(body);
    if(enabled){assert.equal(await checkbox.isChecked(),false);await checkbox.press('Space');assert.equal(await checkbox.isChecked(),true);}
    await image('thread-composer');
    const from=trace.frames.rows.length;
    await send(page,'thread').click();
    const {f:req}=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.post'&&r.f.params.body===body,from);
    assert.equal(req.params.reply_to,root);
    assert.equal(req.params.also_in_chat,enabled?true:undefined);
    const {f:receipt}=await trace.reply(req,from);assert.ok(receipt.result,JSON.stringify(receipt));
    const id=receipt.result.post_id;
    await shown(page,id,'replies');await dom(page,'#thread-form textarea:not([readonly])');
    if(enabled) assert.equal(await checkbox.isChecked(),false);
    await page.locator('#thread-back').click();
    if(enabled) {
      await shown(page,id);
      assert.equal(await post(page,id).count(),1);
      const link=post(page,id).getByRole('button',{name:/Replied in a thread.*Plan the release/});
      await link.waitFor({state:'visible'});
      await image('main-timeline');
      await link.click();await shown(page,id,'replies');await page.locator('#thread-back').click();
    } else {
      await post(page,root).getByRole('button',{name:/^2 replies/}).waitFor({state:'visible'});
      assert.equal(await post(page,id).count(),0);
      await image('main-timeline');
    }
    if(daemon&&!app) {
      const shared=await make('New client shared this reply',{reply_to:root,also_in_chat:true});
      const replies=post(page,root).getByRole('button',{name:/^3 replies/});
      await replies.waitFor({state:'visible'});assert.equal(await post(page,shared.post_id).count(),0);
      await replies.click();await shown(page,shared.post_id,'replies');
    }
    if(enabled) {
      // A fresh profile guarantees earlier catch-up did not load the distant root.
      for(let i=0;i<55;i++) await make(`Intervening main post ${i}`);
      const {page:detached,trace:track}=await visit();
      assert.equal(await post(detached,distant).count(),0);
      const a=await make('A distant shared reply',{reply_to:distant,also_in_chat:true});
      const b=await make('Another distant shared reply',{reply_to:distant,also_in_chat:true});
      const link=post(detached,b.post_id).getByRole('button',{name:/Replied in a thread.*An older root/});
      await link.waitFor({state:'visible'});await shown(detached,a.post_id);
      assert.equal(track.sent('channel.history').filter(({params:p})=>p.thread===distant&&p.limit===1).length,1);
      // A later catch-up page may also legitimately load the old root.
      await link.click();await shown(detached,distant,'replies');await shown(detached,b.post_id,'replies');
    }
    const probes=trace.sent('channel.history').filter(({params:p})=>p.include_shared_replies===true);
    if(!daemon) assert.equal(probes.length,Number(app),'only the new app probes the old daemon, once');
    else if(!app) assert.equal(probes.length,0);
    assert.equal(trace.sent('channel.post',from).length,1);
    assert.deepEqual(errors,[]);
    const plain=await wire.rpc('channel.history',{channel});
    assert.ok(plain.posts.every(row=>row.thread===null));
    console.log(`shared replies: Chromium ${browser.version()}; daemon ${daemon?'new':'old'}, app ${app?'new':'old'}; expected history, reply and navigation`);
    await wire.close();
  } finally {try{await browser?.close();}finally{await rig.close();}}
}

async function firstContact(browser,rig,wire) {
  const recipient='demo/worker', channel=`${recipient}+owner`, body='First contact with an inert seat';
  const backstage=rig.json('worker','post','--to','demo/lead','--body','Read-only before first contact');
  const context=await browser.newContext({viewport,hasTouch:true});
  try {
    const page=await context.newPage(), trace=await traceSocket(page);
    const list=async()=>(await wire.rpc('channel.list')).channels.filter(c=>c.id===channel);
    assert.deepEqual(await list(),[]);
    await openChat(page,rig.origin);const from=trace.frames.rows.length;
    const open=()=>page.getByRole('button',{name:/New message/}).tap();
    const search=()=>page.getByRole('combobox',{name:'Search people and conversations'});
    assert.equal(await page.getByRole('button',{name:/New message/}).count(),1);
    await open();await search().fill('demo/lead+demo/worker');
    await page.getByRole('option',{name:/Read only/i}).tap();
    await shown(page,backstage.post_id);assert.equal(await draft(page).isVisible(),false);
    await page.locator('#home-back').click();await dom(page,'#app[data-pane="home"]');
    await open();await search().fill(recipient);
    await page.getByRole('option',{name:/demo\/worker.*Message person/i}).tap();
    await dom(page,'#channel-people',`To: ${recipient}`);
    assert.deepEqual(await list(),[]);
    assert.equal(trace.sent('channel.history',from).some(f=>f.params.channel===channel),false);
    assert.equal(trace.sent('channel.post',from).length,0);
    assert.equal(trace.sent('channel.seen',from).some(f=>f.params.channel===channel),false);
    assert.equal(trace.frames.rows.slice(from).filter(r=>r.dir==='send'&&r.f.type==='watch').length,0);
    await draft(page).fill(body);await send(page).tap();
    const {f:req}=await trace.frames.next(r=>r.dir==='send'&&r.f.method==='channel.post',from);
    assert.deepEqual(req.params,{to:recipient,body,client_key:req.params.client_key});assert.ok(req.params.client_key);
    const {f:receipt}=await trace.reply(req,from);assert.equal(receipt.result.channel,channel);
    await shown(page,receipt.result.post_id);assert.equal(await post(page,receipt.result.post_id).count(),1);
    assert.deepEqual((await list()).map(r=>[r.id,r.writable,r.last_post]),[[channel,true,receipt.result.post_id]]);
    assert.equal((await wire.rpc('channel.post',req.params)).post_id,receipt.result.post_id);
    assert.deepEqual((await wire.rpc('channel.history',{channel})).posts.map(r=>r.id),[receipt.result.post_id]);
    console.log('real first contact: read-only inspection, local draft, one addressed request, one real row/post after exact-key replay');
  } finally {await context.close();}
}

async function sharedSections(browser,rig) {
  const path='/settings/sections', filed='demo/worker+owner';
  const contexts=await Promise.all([browser.newContext({viewport,hasTouch:true}),browser.newContext({viewport:{width:1897,height:1100}})]);
  const [phone,desktop]=await Promise.all(contexts.map(c=>c.newPage()));
  const request=(page,status)=>page.waitForResponse(r=>r.url()===rig.origin+path&&r.request().method()==='PUT'&&r.status()===status);
  const add=page=>choice(page,'+ New section'), editor=page=>page.locator('#section-editor');
  const filedRow=page=>page.locator(`#channels [data-channel="${filed}"]`);
  const labels=page=>page.locator('#channels [data-user-section] .sect').allTextContents();
  const form=(page,name)=>editor(page).getByRole('textbox',{name:'Section name'}).fill(name);
  const commit=async(page,label='Save',status=200)=>{
    const response=request(page,status);await choice(editor(page),label).click();return (await response).json();
  };
  const current=page=>page.evaluate(async path=>{
    const r=await fetch(path,{cache:'no-store'});if(!r.ok) throw new Error(`section GET ${r.status}`);return r.json();
  },path);
  const dial=await rig.wire();
  const history=async wire=>(await wire.rpc('channel.history',{channel:filed})).posts;
  try {
    const traces=await Promise.all([phone,desktop].map(p=>traceSocket(p)));
    await Promise.all([phone,desktop].map(p=>openChat(p,rig.origin)));
    assert.equal(await editor(phone).count(),1,'real shell has no custom section editor');
    await Promise.all([phone,desktop].map(p=>add(p).waitFor()));
    assert.deepEqual(await current(phone),{revision:0,sections:[]});
    const before=await history(dial), checkpoints=traces.map(t=>t.frames.rows.length);
    const name='Learning', options=page=>choice(page,`${name} section options`);
    const cdp=await phone.context().newCDPSession(phone);await phone.clock.install();
    async function move(page) {
      if(page===desktop) return filedRow(page).click({button:'right'});
      const rect=await filedRow(phone).boundingBox();assert.ok(rect);
      await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{x:rect.x+28,y:rect.y+rect.height/2,id:1}]});
      await phone.clock.runFor(500);assert.equal(await editor(phone).isVisible(),false);
      await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});await editor(phone).waitFor();
    }
    await add(desktop).click();await form(desktop,'Builds');
    await move(phone);await choice(editor(phone),'New section…').tap();await form(phone,name);
    const one=await commit(phone);assert.equal(one.revision,1);assert.deepEqual(one.sections.map(s=>[s.name,s.channels]),[[name,[filed]]]);
    assert.deepEqual(await commit(desktop,'Save',409),one);
    await desktop.getByRole('status').filter({hasText:'Sections changed on another device'}).waitFor();
    await add(desktop).click();await form(desktop,'Builds');assert.equal((await commit(desktop)).revision,2);
    await choice(desktop,'Builds section options').click();const newest=await commit(desktop,'Move up');
    assert.equal(newest.revision,3);assert.deepEqual(newest.sections.map(s=>s.name),['Builds',name]);
    assert.deepEqual(await history(dial),before);
    assert.ok((await dial.rpc('channel.list')).channels.some(row=>row.id===filed&&row.writable&&row.last_post));
    for(const [i,t] of traces.entries()) assert.deepEqual(t.frames.rows.slice(checkpoints[i])
      .filter(r=>r.dir==='send'&&/^channel\.(post|seen|edit|remove|react)$/.test(r.f.method??'')),[]);
    // Archive changes only the sidebar projection, including across a real bridge restart.
    const archived=page=>page.locator('#channels details').filter({has:page.locator('summary',{hasText:'Archived'})});
    await move(desktop);await choice(editor(desktop),'Archive').click();await choice(desktop,'Undo').waitFor();
    assert.equal(await filedRow(desktop).isVisible(),false);assert.equal(await filedRow(phone).isVisible(),true);
    assert.deepEqual(await history(dial),before);
    await dial.close();
    await rig.stopBridge();await Promise.all([phone,desktop].map(p=>dom(p,'#app:not([data-phase="live"])')));
    await rig.startBridge();await Promise.all([phone,desktop].map(p=>alive(p)));
    for(const page of [phone,desktop]) {
      await dom(page,'#channels details:has(summary) summary','Archived · 1');assert.equal(await filedRow(page).isVisible(),false);
    }
    const restored=page=>page.locator(`[data-user-section] [data-channel="${filed}"]`).waitFor();
    await archived(desktop).locator('summary').click();await archived(desktop).getByRole('button',{name:/^Restore /}).click();await restored(desktop);
    await archived(phone).locator('summary').click();await restored(phone);
    for(const [i,t] of traces.entries()) assert.deepEqual(t.frames.rows.slice(checkpoints[i]).filter(r=>r.dir==='send'&&/^channel\.(post|seen|edit|remove|react)$/.test(r.f.method??'')),[]);
    for(const [page,width] of [[phone,412],[desktop,1897]]) {
      await options(page).waitFor();
      await page.waitForFunction(()=>[...document.querySelectorAll('#channels [data-user-section] .sect')].map(x=>x.textContent).join(',')==='Builds,Learning');
      assert.deepEqual(await labels(page),['Builds',name]);assert.deepEqual(await current(page),newest);
      const shot=async frame=>{const dir=process.env.ATM_CHAT_TEST_SHOTS;if(dir){mkdirSync(dir,{recursive:true});await page.screenshot({path:join(dir,`sections-${frame}-${width}.png`)});}};
      await shot('home');await options(page).press('Enter');await shot('options');await choice(editor(page),'Cancel').click();
      await move(page);assert.equal(await editor(page).getAttribute('aria-label'),'Conversation actions');
      await shot('move');await choice(editor(page),'Close').press('Enter');
    }
    // Restore the flat layout before unrelated real-smoke cases continue.
    const reset=await phone.evaluate(async([path,revision])=>(await fetch(path,{method:'PUT',headers:{'Content-Type':'application/json'},body:JSON.stringify({revision,sections:[]})})).status,[path,newest.revision]);
    assert.equal(reset,200);
    console.log('real sections: HTTP 200 → 409 on stale device → explicit retry/reorder; two contexts converge after bridge restart; no daemon writes');
  } finally {await dial.close();await Promise.all(contexts.map(c=>c.close()));}
}

async function dashboardSmoke(browser,rig) {
  const context=await browser.newContext({viewport,deviceScaleFactor:1});
  const slot=join(rig.dashboardDir,'demo/worker'), key='worker--board', bundle=join(slot,`${key}.page`);
  const endpoint=`/dashboard/pages/${key}?channel=demo`, catalog='/dashboard/catalog?channel=demo';
  const title='Build dashboard', second='Replacement dashboard';
  const dir=process.env.ATM_CHAT_TEST_SHOTS;
  let revision=0;
  function publish(name) {
    const staged=join(slot,'.staged');
    const manifest={title:name,updated_at:1795467600000+(++revision)*1000,preview:[{label:'Checks passed',tone:'done',percent:100},{label:'Review in progress',tone:'active',percent:60}]};
    // Synthetic marker only: even a failing policy does not run a network probe.
    const html=`<!doctype html><style>body{font:16px system-ui;background:#eff6ef;color:#1a341f;margin:1rem}rect{fill:#3d8247}</style>
      <h1>${name}</h1><p id="script-state">Script is blocked</p><svg width="210" height="72" role="img" aria-label="Completed checks"><rect x="3" y="5" width="170" height="22" rx="4"/><rect x="3" y="44" width="95" height="22" rx="4"/></svg>
      <script>document.getElementById('script-state').textContent='Unexpected script execution';</script>`;
    writeFileSync(staged,JSON.stringify(manifest)+'\n'+html);renameSync(staged,bundle);
  }
  const page=await context.newPage(), childRequests=[], catalogResponses=[];
  page.on('response',r=>{if(r.url().includes('/dashboard/catalog')) void r.text().then(body=>catalogResponses.push([r.status(),body])).catch(()=>{});});
  try {
    publish(title);
    page.on('request',r=>{try {if(r.frame().parentFrame()) childRequests.push(r.url());} catch { /* worker request */ }});
    const policy=await assertShellPolicy(await openChat(page,rig.origin),rig.origin);
    await page.waitForFunction(()=>!!navigator.serviceWorker.controller);
    assert.equal(await page.evaluate(async()=> (await caches.match('/index.html'))?.headers.get('content-security-policy')),policy);
    const latest=async expected=>{
      for await(const _ of ticks(200,undefined,{signal:AbortSignal.timeout(30_000)})) {
        const observed=await page.evaluate(async path=>{
          const res=await fetch(path,{cache:'no-store'});return res.ok?await res.json():null;
        },catalog);
        if(observed&&(observed.pages[0]?.title??'')===expected) return;
      }
    };
    await latest(title);
    await page.locator('[data-channel="demo"]').click();
    const launcher=page.locator('#open-details');
    assert.equal(await launcher.getAttribute('aria-controls'),'details');await launcher.click();
    await choice(page,'Dashboard').click();
    const iframe=page.locator('#details-info iframe'), frame=iframe.contentFrame();
    assert.equal(await iframe.count(),0,'cards are passive');
    const show=async name=>{
      await choice(page,name).click();await frame.getByRole('heading',{name}).waitFor();
      assert.equal(await iframe.getAttribute('sandbox'),'');
      assert.equal(await frame.locator('#script-state').textContent(),'Script is blocked');
      assert.equal(await frame.getByRole('img',{name:'Completed checks'}).count(),1);
    };
    if(dir) mkdirSync(dir,{recursive:true});
    for(const width of [412,1897]) {
      await page.setViewportSize({width,height:width===412?915:1050});
      await choice(page,title).waitFor();
      if(dir) await page.screenshot({path:join(dir,`${width}-dashboard-cards.png`)});
      await show(title);
      if(dir) await page.screenshot({path:join(dir,`${width}-dashboard-page.png`)});
      await choice(page,'Back to Dashboard').click();await choice(page,title).waitFor();
    }
    await context.addCookies([{name:'d1_fixture',value:'synthetic',url:rig.origin}]);
    await page.evaluate(()=>localStorage.setItem('d1_fixture','synthetic'));
    publish(second);await latest(second);await choice(page,'Refresh dashboard').click();await show(second);
    assert.equal(await iframe.evaluate(el=>el.contentDocument===null),true);
    assert.deepEqual(await frame.locator('body').evaluate(()=>{
      const denied=touch=>{try{touch();return false;}catch(e){return e.name==='SecurityError';}};
      return [origin,denied(()=>parent.document.body),denied(()=>document.cookie),denied(()=>localStorage.getItem('d1_fixture'))];
    }),['null',true,true,true]);
    const request=(path,headers)=>context.request.get(rig.origin+path,{ignoreHTTPSErrors:true,headers});
    assert.equal((await request(endpoint)).status(),403,'no raw document');
    const url=page.url();await choice(page,'Full screen').click();
    await choice(page,'Exit full screen').waitFor();assert.equal(page.url(),url);
    assert.equal(await page.locator('.dashboard-page').evaluate(d=>d.contains(document.fullscreenElement)),true);
    await choice(page,'Exit full screen').press('Escape');await choice(page,'Full screen').waitFor();
    assert.equal(await page.evaluate(()=>document.fullscreenElement),null);
    assert.equal(page.url(),url);assert.ok(childRequests.length>=3);
    assert.ok(childRequests.every(u=>u===rig.origin+endpoint),JSON.stringify(childRequests));
    await choice(page,'Back to Dashboard').click();await choice(page,second).waitFor();
    assert.equal(new URL(page.url()).origin,rig.origin);
    assert.deepEqual(await page.evaluate(async paths=>{
      return Promise.all(paths.map(async path=>!(await caches.match(path))));
    },[catalog,endpoint]),[true,true],'Dashboard resources must not enter the shell cache');
    rmSync(bundle);await latest('');await choice(page,'Refresh dashboard').click();
    await page.getByText('No pages published yet.').waitFor();assert.equal(await iframe.count(),0);
    rig.setLogin('fixture-other');
    try {
      assert.equal((await request(catalog)).status(),403);
      assert.equal((await request(endpoint,{'Sec-Fetch-Dest':'iframe','Sec-Fetch-Site':'same-origin'})).status(),403);
    } finally {rig.setLogin(rig.login);}
    console.log(`static dashboard: Chromium ${browser.version()}, changed/replaced/withdrawn without restart, inert script, opaque frame and parent chat retained`);
  } catch(error) {
    console.error('dashboard fixture:',await page.evaluate(()=>({pane:document.querySelector('#app')?.getAttribute('data-pane'),
      phase:document.querySelector('#app')?.getAttribute('data-phase'),info:document.querySelector('#details-info')?.textContent,
      selected:document.querySelector('#details-tabs [aria-pressed=true]')?.textContent})).catch(()=>null),catalogResponses.slice(-5));
    throw error;
  } finally {await context.close();}
}

export async function realSmoke(binaries) {
  const rig=await realRig(binaries,{files:true,sections:true,dashboard:true});let browser;
  try {
    const first=await rig.wire();assert.ok(first.connected.methods.includes('org.tree'));
    const {chromium}=await import(pathToFileURL(process.env.ATM_CHAT_TEST_PLAYWRIGHT));
    // Page-level ignoreHTTPSErrors does not suffice for worker registration.
    browser=await chromium.launch({args:['--disable-background-networking','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      `--ignore-certificate-errors-spki-list=${rig.certificatePin}`]});
    await checkFrameDenial(browser,`${rig.origin}/`);
    console.log('real shell: Chromium blocked cross-origin framing');
    await firstContact(browser,rig,first);await first.close();
    await sharedSections(browser,rig);
    const wire=await rig.wire(), seeded=await seed(rig,wire);
    const context=await browser.newContext({viewport,deviceScaleFactor:1,hasTouch:true});
    const external=[], errors=[];
    context.on('request',request=>{if(new URL(request.url()).origin!==rig.origin)external.push(request.url());});
    const page=await context.newPage();page.on('pageerror',error=>errors.push(error.message));
    const cdp=await context.newCDPSession(page);await cdp.send('Network.enable');
    const origins=[];
    cdp.on('Network.webSocketWillSendHandshakeRequest',e=>origins.push(e.request.headers.Origin));
    const trace=await traceSocket(page);
    await chat(page,rig,wire,trace,seeded,cdp);await reconnect(page,rig,wire,trace);
    await mentionsFlow(page,rig,trace,seeded.direct);
    await photosBrowser(browser,rig,wire,seeded,dom);await wire.close();
    await desktopReturn(browser,rig,external,errors);
    await dashboardSmoke(browser,rig);
    await diagnostics(page,rig,trace);
    assert.ok(origins.length&&origins.every(origin=>origin===rig.origin),JSON.stringify(origins));
    assert.deepEqual(external,[]);assert.deepEqual(errors,[]);
    console.log(`real smoke: Chromium ${browser.version()}, loopback only, 412/840/1897 CSS px`);
  } finally {try {await browser?.close();} finally {await rig.close();}}
}
