import {execFileSync} from 'node:child_process';
import {appendFileSync,cpSync,mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,launch,openChannel,openThread,postSelector,waitForPost,withChat} from './message-rig.mjs';

let browser, work, successor, replacement;
const replacementShell='<!-- second waiting shell fixture -->';
const changedShell='<!-- waiting shell fixture -->';
beforeAll(async()=>{
  browser=await launch();
  work=mkdtempSync(join(tmpdir(),'atm-update-'));successor=join(work,'dist');
  cpSync(resolve(process.env.ATM_CHAT_TEST_DIST??'dist'),successor,{recursive:true});
  appendFileSync(join(successor,'index.html'),'\n'+changedShell+'\n');
  execFileSync(process.execPath,['scripts/build-shell.mjs',successor],{timeout:30_000});
  replacement=join(work,'replacement');cpSync(successor,replacement,{recursive:true});
  appendFileSync(join(replacement,'index.html'),'\n'+replacementShell+'\n');
  execFileSync(process.execPath,['scripts/build-shell.mjs',replacement],{timeout:30_000});
});
afterAll(async()=>{
  try {await browser?.close();} finally {if(work) rmSync(work,{recursive:true,force:true});}
});
const phone={viewport:{width:390,height:844},hasTouch:true,isMobile:true,serviceWorkers:'allow'};
const onPhone=run=>withChat(browser,run,phone);
const reload=p=>p.locator('#update-reload'), unblocked=p=>p.locator('#update-banner strong',{hasText:/^Update ready$/});
const phase=p=>dom(p,'#app[data-phase=live]');
const form=(p,pane='channel')=>p.locator(`#${pane}-form`);
const draft=(p,pane)=>form(p,pane).locator('textarea');
const slot=p=>p.evaluate(()=>history.state);
const ready=p=>p.evaluate(async()=>{
  await navigator.serviceWorker.ready;
  if(!navigator.serviceWorker.controller)
    await new Promise(resolve=>navigator.serviceWorker.addEventListener('controllerchange',resolve,{once:true}));
});
async function offer(page,server,dist=successor) {
  await ready(page);server.publish(dist);
  await page.evaluate(async(replacing)=>{
    const reg=await navigator.serviceWorker.getRegistration(), prior=reg.waiting;
    if(prior&&!replacing) return;
    const waiting=new Promise((resolve,reject)=>{
      const watch=()=>{
        const w=reg.installing??reg.waiting;if(!w||w===prior) return;
        const check=()=>{
          if(w.state==='installed') resolve();
          if(w.state==='redundant') reject(new Error('fixture update did not install'));
        };
        w.addEventListener('statechange',check);check();
      };
      reg.addEventListener('updatefound',watch,{once:true});watch();
    });
    await reg.update();await waiting;
  },dist!==successor);
  await reload(page).waitFor();
}
async function witness(page,fault) {
  const activations=[], docs=[];
  page.on('console',m=>{if(m.text().startsWith('update-fixture:')) activations.push(m.text().slice(15));});
  page.on('response',r=>{if(r.request().isNavigationRequest()&&r.request().resourceType()==='document') docs.push(r);});
  await page.addInitScript(fault=>{
    const post=ServiceWorker.prototype.postMessage;
    ServiceWorker.prototype.postMessage=function(message,...transfer){
      const send=()=>Reflect.apply(post,this,[message,...transfer]);
      if(message==='activate') {
        const once=fault;fault=undefined;
        if(once==='throw') throw new DOMException('Fixture rejected activation','InvalidStateError');
        if(once==='redundant') {window.delayedActivation=send;return;}
        console.log('update-fixture:'+document.querySelector('#update-banner strong')?.textContent);
      }
      return send();
    };
  },fault);
  return {activations,docs};
}
// The label keeps one line inside the bar; the text wraps beside it and nothing leaves the viewport.
const layout=p=>p.evaluate(()=>{
  const bar=document.getElementById('update-banner'), button=document.getElementById('update-reload'), text=bar.querySelector('strong');
  const rects=node=>{const range=document.createRange();range.selectNodeContents(node);return [...range.getClientRects()];};
  const lines=node=>new Set(rects(node).map(r=>Math.round(r.top))).size;
  const inside=(r,box)=>r.left>=box.left-.5&&r.right<=box.right+.5&&r.top>=box.top-.5&&r.bottom<=box.bottom+.5;
  const frame=bar.getBoundingClientRect(), box=button.getBoundingClientRect();
  return {labelLines:lines(button),labelVisible:rects(button).every(r=>inside(r,box))&&inside(box,frame)&&box.right<=innerWidth,
    textLines:lines(text),textBeside:rects(text).every(r=>inside(r,frame)&&r.right<=box.left+.5),
    pageOverflow:document.documentElement.scrollWidth>innerWidth};
});
async function blocked(page,trace,message) {
  const count=trace.docs.length;
  await reload(page).tap();
  const notice=page.locator('#update-banner strong');
  expect(await notice.textContent()).toMatch(message);
  expect(await notice.getAttribute('role')).toBe('status');
  expect(await reload(page).isEnabled()).toBe(true);
  expect(await reload(page).evaluate(b=>b.getBoundingClientRect().right<=innerWidth)).toBe(true);
  expect(await layout(page)).toMatchObject({labelLines:1,labelVisible:true,textBeside:true,pageOverflow:false});
  expect(trace.activations).toEqual([]);expect(trace.docs).toHaveLength(count);
  expect(await page.evaluate(async()=>(await navigator.serviceWorker.getRegistration()).waiting?.state)).toBe('installed');
}
async function applies(page,trace) {
  const count=trace.docs.length;
  const nav=page.waitForResponse(r=>r.request().isNavigationRequest()&&r.request().resourceType()==='document');
  await reload(page).tap();const doc=await nav;
  expect(doc.fromServiceWorker()).toBe(true);expect(await doc.text()).toContain(changedShell);
  await phase(page);await ready(page);await reload(page).waitFor({state:'hidden'});
  expect(await page.locator('#update-banner strong').textContent()).toBe('Update ready');
  expect(trace.activations).toEqual(['Update ready']);expect(trace.docs).toHaveLength(count+1);
}
async function visit(page,channel,thread) {
  await page.evaluate(([c,t])=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{
    data:{notice:new URLSearchParams(t?{c,t}:{c}).toString()},
  })),[channel,thread]);
  await page.waitForFunction(([c,t])=>history.state?.view?.channel===c&&history.state.view.thread===(t??undefined),[channel,thread]);
}
async function attach(page,scope) {
  await form(page,scope).getByRole('button',{name:'Attach',exact:true}).tap();
  const chosen=page.waitForEvent('filechooser');
  await form(page,scope).getByRole('button',{name:'Files',exact:true}).tap();
  await (await chosen).setFiles({name:'note.txt',mimeType:'text/plain',buffer:Buffer.from('note')});
  await form(page,scope).getByText(/note\.txt/).waitFor();
}

test.each([[1,false],[2,false],[1,true]])('Reload identifies a pending thread send (%i blocker(s), identity denial: %s)',(n,denied)=>onPhone(async(page,server)=>{
  // The 32-byte project slug has no hyphen at which the banner can wrap it.
  const trace=await witness(page), first=n===1?'beta':'w'.repeat(32);
  const second='gamma', channels=[first,second].slice(0,n), replies=new Map(), posts=new Map();
  for(const address of channels) {
    server.fake.addChannel(address,'channel',['owner',`${address}/lead`]);
    const root=server.fake.inject(address,`Thread in ${address}`);
    const reply=server.fake.inject(address,'Fixture reply',{thread:root.id});
    replies.set(address,{root,reply});
  }
  await page.route('**/upload?*',r=>r.fulfill({status:201,json:{path:'/fixture/note.txt',size:4}}));
  server.control.drop=(f,result)=>{
    const label=f.params?.body;
    if(f.method!=='channel.post'||!channels.includes(label)||posts.has(label)) return false;
    posts.set(label,result.post_id);return true;
  };
  await openChannel(page,server,first);
  for(const address of channels) {
    if(address!==first) await visit(page,address);
    const {root,reply}=replies.get(address);
    await waitForPost(page,root.id);await openThread(page,root.id);await waitForPost(page,reply.id,'replies');
    await draft(page,'thread').fill(address);await attach(page,'thread');
    await form(page,'thread').locator('button[type=submit]').tap();
    await form(page,'thread').getByText('Not sure it sent.',{exact:true}).waitFor();await phase(page);
  }
  await visit(page,'demo');await offer(page,server);
  await blocked(page,trace,new RegExp(`send in #${first}${n===2?' .*\\+1 more':''}.*Retry`,'i'));
  if(denied) {
    server.control.health='identity';server.control.refusal='identity';server.disconnect();
    await dom(page,'#app[data-phase=identity][data-pane=home]');
    expect(await page.locator('#update-banner strong').textContent()).not.toContain('#beta');
    await blocked(page,trace,/send\..*Retry/i);return;
  }
  for(const address of channels) {
    await visit(page,address,replies.get(address).root.id);
    await form(page,'thread').getByRole('button',{name:'Retry',exact:true}).tap();
    await page.waitForFunction(()=>!document.querySelector('#thread-form textarea')?.readOnly);
    const attempts=server.frames.filter(f=>f.method==='channel.post'&&f.params.body===address);
    expect(attempts).toHaveLength(2);expect(attempts[1].params).toEqual(attempts[0].params);
    expect(await page.locator(postSelector(posts.get(address),'replies')).count()).toBe(1);
    if(n===2&&address===first) expect(await page.locator('#update-banner strong').textContent()).toMatch(/send in #gamma.*Retry/i);
  }
  await unblocked(page).waitFor();await applies(page,trace);
}));

test('Reload names a decision’s chat while its answer is held or refused, then clears on canonical close',()=>onPhone(async(page,server)=>{
  const trace=await witness(page), held=Promise.withResolvers();
  const post=server.fake.inject('demo','Fixture decision for update',{kind:'question'});
  const id=server.fake.ask(post.body,false,{channel:'demo',post_id:post.id});
  const call=server.fake.call;
  server.fake.call=(method,params)=>method==='decision.resolve'&&params.id===id?{error:{code:'refused',message:'Fixture refusal'}}:call(method,params);
  await page.routeWebSocket('**/ws',route=>{
    const link=route.connectToServer();
    route.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(f.method==='decision.resolve'&&f.params.id===id) {held.resolve(()=>link.send(raw));return;}
      link.send(raw);
    });
  });
  await openChannel(page,server);await waitForPost(page,post.id);await offer(page,server);
  const row=page.locator(postSelector(post.id));
  await row.getByRole('button',{name:'First sample',exact:true}).tap();const release=await held.promise;
  await row.getByText('Checking answer…',{exact:true}).waitFor();
  await blocked(page,trace,/decision in #demo.*Retry/i);
  release();await row.getByRole('button',{name:'Retry',exact:true}).waitFor();
  await visit(page,'demo/lead+owner');await blocked(page,trace,/decision in #demo.*Retry/i);
  expect(call('decision.resolve',{id,option:'First sample'}).decision.status).toBe('resolved');
  await unblocked(page).waitFor();await applies(page,trace);
}));

async function denyResumeWrite(page) {
  await page.addInitScript(()=>{
    const write=Storage.prototype.setItem;
    Storage.prototype.setItem=function(key,value){
      if(this===sessionStorage&&key==='atm-chat-resume-1') throw new DOMException('Fixture quota exhausted','QuotaExceededError');
      return Reflect.apply(write,this,[key,value]);
    };
  });
}

test('Reload explains a failed draft save and clears the notice when the draft is cleared',()=>onPhone(async(page,server)=>{
  const trace=await witness(page);await denyResumeWrite(page);
  await openChannel(page,server);await draft(page).fill('Copy this draft before clearing');await offer(page,server);
  await blocked(page,trace,/couldn.t save.*draft.*copy.*clear/i);
  expect(await draft(page).inputValue()).toBe('Copy this draft before clearing');
  await draft(page).fill('');await unblocked(page).waitFor();await applies(page,trace);
}));

test('Reload identifies a share-only draft in another thread and preserves the choice',()=>onPhone(async(page,server)=>{
  const trace=await witness(page), dm='demo/lead+owner';
  const root=server.fake.inject(dm,'Meet by the station tomorrow morning with the entire group');
  server.fake.inject(dm,'Thread reply',{thread:root.id});await denyResumeWrite(page);
  await openChannel(page,server,dm);await waitForPost(page,root.id);await openThread(page,root.id);
  const share=page.getByRole('checkbox',{name:'Also send to chat'});
  await share.check();await draft(page,'thread').fill('Text and sharing');await visit(page,'demo');await offer(page,server);
  await reload(page).tap();const reason=()=>page.locator('#update-banner strong').textContent();
  expect(await reason()).toMatch(/demo\/lead/);expect(await reason()).toMatch(/copy.*clear/i);expect(await reason()).toMatch(/uncheck.*also send to chat/i);
  await visit(page,dm,root.id);await draft(page,'thread').fill('');await visit(page,'demo');await reload(page).tap();
  expect(await reason()).toContain('Meet by the station');expect(await reason()).toContain('demo/lead');
  expect(await reason()).not.toContain('entire group');expect(await reason()).not.toContain(`thread ${root.id}`);
  expect(await reason()).toMatch(/uncheck.*also send to chat/i);expect(await reason()).not.toMatch(/copy/i);
  await visit(page,dm,root.id);expect(await share.isChecked()).toBe(true);await share.uncheck();await unblocked(page).waitFor();await applies(page,trace);
}));

test('Reload labels a draft with no loaded root as a thread without a raw post id',()=>onPhone(async(page,server)=>{
  const trace=await witness(page);
  await page.goto(`${server.origin}/blank-fixture`);
  await page.evaluate(()=>sessionStorage.setItem('atm-chat-resume-1',JSON.stringify({marks:[],
    drafts:[[JSON.stringify(['demo','m9999']),{text:'',start:0,end:0,share:true}]]})));
  await denyResumeWrite(page);await openChannel(page,server);await offer(page,server);
  await blocked(page,trace,/draft in a thread in #demo.*uncheck.*also send to chat/i);
  expect(await page.locator('#update-banner strong').textContent()).not.toContain('m9999');
}));

const desktop={viewport:{width:1280,height:800},hasTouch:true,serviceWorkers:'allow'};
test.each([['390 px phone',phone],['1280 px',desktop]])('the longest draft veto wraps beside a one-line Reload label (%s)',(_,options)=>withChat(browser,async(page,server)=>{
  // A 32-byte project slug, a full thread excerpt and both remedies: the longest text the bar can show.
  const trace=await witness(page), project='w'.repeat(32);
  server.fake.addChannel(project,'channel',['owner',`${project}/lead`]);
  const root=server.fake.inject(project,'Meet by the station tomorrow morning with the entire group');
  server.fake.inject(project,'Thread reply',{thread:root.id});await denyResumeWrite(page);
  await openChannel(page,server,project);await waitForPost(page,root.id);await openThread(page,root.id);
  await page.getByRole('checkbox',{name:'Also send to chat'}).check();await draft(page,'thread').fill('Text and sharing');
  await visit(page,'demo');await offer(page,server);
  await blocked(page,trace,/in the thread “Meet by the station tomorrow mor” in #w{32}\. Copy the text.*Uncheck.*Then Reload\.$/);
  expect((await layout(page)).textLines).toBeGreaterThan(1);
},options));

test('shortening a quota-blocked draft drops stale advice without a render-time resume write',()=>onPhone(async(page,server)=>{
  const trace=await witness(page);await openChannel(page,server);await draft(page).fill('x'.repeat(12000));await offer(page,server);
  await page.evaluate(()=>{
    // Leave space for a short resume record, not the current draft, in this origin's real storage.
    let lo=0,hi=6*1024*1024;
    while(lo<hi) {const n=Math.ceil((lo+hi)/2);try {sessionStorage.setItem('fixture','0'.repeat(n));lo=n;}
      catch(e) {if(e.name!=='QuotaExceededError') throw e;hi=n-1;}}
    sessionStorage.setItem('fixture','0'.repeat(lo-5000));
    const write=Storage.prototype.setItem;window.resumeWrites=0;Storage.prototype.setItem=function(k,v){
      if(this===sessionStorage&&k==='atm-chat-resume-1') window.resumeWrites++;return write.call(this,k,v);
    };
  });
  await blocked(page,trace,/couldn.t save.*draft/i);await draft(page).fill('Keep');
  const status=await page.locator('#update-banner strong').textContent();expect(status).not.toMatch(/couldn.t save|clear the box/i);
  expect(await page.evaluate(()=>window.resumeWrites)).toBe(1);await applies(page,trace);expect(await draft(page).inputValue()).toBe('Keep');
}));

test('after a DM send settles Reload does not forget a failed draft save in another chat',()=>onPhone(async(page,server)=>{
  const trace=await witness(page), dm='demo/lead+owner';await denyResumeWrite(page);
  await page.route('**/upload?*',r=>r.fulfill({status:201,json:{path:'/fixture/note.txt',size:4}}));
  server.control.drop=f=>f.method==='channel.post'&&f.params.body==='DM file';
  await openChannel(page,server);await draft(page).fill('Keep my project draft');await offer(page,server);await blocked(page,trace,/draft/i);
  await visit(page,dm);await draft(page).fill('DM file');await attach(page,'channel');await form(page).locator('button[type=submit]').tap();
  await form(page).getByText('Not sure it sent.',{exact:true}).waitFor();await phase(page);
  const reason=()=>page.locator('#update-banner strong').textContent();expect(await reason()).toMatch(/send in demo\/lead/);
  await blocked(page,trace,/send in demo\/lead/);server.control.drop=undefined;await form(page).getByRole('button',{name:'Retry',exact:true}).tap();
  await page.waitForFunction(()=>!document.querySelector('#channel-form textarea').readOnly);
  expect(await reason()).not.toBe('Update ready');expect(await reason()).not.toMatch(/send in demo\/lead/);
  await blocked(page,trace,/draft in #demo/i);await visit(page,'demo');await draft(page).fill('');await unblocked(page).waitFor();await applies(page,trace);
}));

test.each(['throw','redundant'])('Reload recovers if the accepted worker cannot take over (%s)',kind=>onPhone(async(page,server)=>{
  const trace=await witness(page,kind);
  await openChannel(page,server);await offer(page,server);await reload(page).tap();
  if(kind==='redundant') {
    const newer=join(work,'newer');cpSync(successor,newer,{recursive:true});appendFileSync(join(newer,'index.html'),'<!-- replacement -->');
    execFileSync(process.execPath,['scripts/build-shell.mjs',newer],{timeout:30_000});server.publish(newer);
    await page.evaluate(async()=>{
      const reg=await navigator.serviceWorker.getRegistration(), old=reg.waiting;
      const replaced=new Promise(done=>{
        const check=()=>{if(old.state==='redundant'&&reg.waiting?.state==='installed') done();};
        old.addEventListener('statechange',check);reg.addEventListener('updatefound',()=>reg.installing?.addEventListener('statechange',check));
      });
      await reg.update();await replaced;window.delayedActivation();
    });
    // The delayed message went to the redundant worker, not the replacement.
  } else expect(await page.locator('#update-banner strong').textContent()).not.toBe('Update ready');
  expect(await reload(page).isEnabled()).toBe(true);expect(trace.activations).toEqual([]);
  await applies(page,trace);
}));

test.each(['throw','redundant'])('an abandoned activation does not restore a draft cleared before ordinary reload (%s)',kind=>onPhone(async(page,server)=>{
  const trace=await witness(page,kind);
  await openChannel(page,server);await draft(page).fill('Discard this obsolete draft');
  await offer(page,server);await reload(page).tap();
  if(kind==='redundant') await offer(page,server,replacement);
  expect(await reload(page).isEnabled()).toBe(true);expect(trace.activations).toEqual([]);
  expect(await draft(page).inputValue()).toBe('Discard this obsolete draft');
  await draft(page).fill('');
  const doc=await page.reload();expect(doc.fromServiceWorker()).toBe(true);
  expect(await doc.text()).not.toContain(changedShell);await phase(page);
  expect(await draft(page).inputValue()).toBe('');
  await reload(page).waitFor(); // An ordinary reload didn't activate the waiting worker.
}));

test('an unchanged draft veto stays visible on the next update after a peer accepts the first',()=>onPhone(async(page,server)=>{
  const trace=await witness(page);await denyResumeWrite(page);
  await openChannel(page,server);await draft(page).fill('Keep this draft despite the peer update');
  const peer=await page.context().newPage();await openChannel(peer,server);
  try {
    await offer(page,server);await blocked(page,trace,/couldn.t save.*draft in #demo/i);
    const peerNav=peer.waitForResponse(r=>r.request().isNavigationRequest()&&r.request().resourceType()==='document');
    await reload(peer).tap();expect(await (await peerNav).text()).toContain(changedShell);await phase(peer);
    await reload(page).waitFor({state:'hidden'});
    await offer(page,server,replacement);
    expect(await page.locator('#update-banner strong').textContent()).toMatch(/couldn.t save.*draft in #demo/i);
    expect(trace.docs).toHaveLength(1);
    expect(await draft(page).inputValue()).toBe('Keep this draft despite the peer update');
    await blocked(page,trace,/couldn.t save.*draft in #demo/i);
  } finally {await peer.close();}
}));

test('normal Reload applies once without blocker text and keeps the view and draft',()=>onPhone(async(page,server)=>{
  const trace=await witness(page);
  await openChannel(page,server);const prior=await slot(page);
  await draft(page).fill('Keep this draft through an update');await offer(page,server);
  await unblocked(page).waitFor();await applies(page,trace);
  expect(await slot(page)).toEqual(prior);
  expect(await draft(page).inputValue()).toBe('Keep this draft through an update');
}));
