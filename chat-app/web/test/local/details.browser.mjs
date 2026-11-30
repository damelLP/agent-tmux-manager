import { join } from 'node:path';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, frame, launch, openChannel, openThread, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

const prefix='/fixture/details/';
const markdown='# Release notes\n\n**The sealed checks passed.**\n\n- Web build\n- Browser review\n'.padEnd(2048,' ');
const gif=Buffer.from('R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7','base64');
const details=page=>page.locator('#details');
const toggle=page=>page.getByRole('button',{name:/^Details for /});
const tab=(page,name)=>details(page).getByRole('button',{name,exact:true});
const viewer=page=>page.locator('#photo-view');
const documentFile=(page,name)=>details(page).getByText(name,{exact:true});
const older=page=>details(page).getByRole('button',{name:'Show older files',exact:true});
const channelFrames=(server,method)=>server.frames.filter(f=>f.method===`channel.${method}`&&f.params.channel==='demo');
const fileRequests=server=>server.http.flatMap(r=>{
  const url=new URL(r.url,server.origin), path=url.searchParams.get('p');
  return url.pathname==='/file'&&path?[{method:r.method,path,thumb:url.searchParams.get('thumb')}]:[];
});
function requestFile(req,server) {
  const url=new URL(req.url,server.origin), path=url.searchParams.get('p');
  return url.pathname==='/file'&&path?.startsWith(prefix)?[path.slice(prefix.length),url.searchParams.has('thumb')]:[];
}
function send(res,req,body,type='text/plain; charset=utf-8',length=Buffer.byteLength(body)) {
  res.writeHead(200,{'Content-Type':type,'Content-Length':length,'Cache-Control':'private, max-age=31536000, immutable'});
  res.end(req.method==='HEAD'?undefined:body);
}
async function enter(page){
  // Fail on missing UI at RED, not on an unbounded fixture wait.
  expect(await toggle(page).count()).toBe(1);
  await toggle(page).click();
  expect(await details(page).isVisible()).toBe(true);
}
async function pressed(page,name) {
  expect(await tab(page,name).getAttribute('aria-pressed')).toBe('true');
}
const settleTab=async(page,name)=>{
  await page.waitForFunction(name=>[...document.querySelectorAll('#details button[aria-pressed=true]')].some(b=>b.textContent===name),name);
};
const snapshot=async(page,width,state)=>{
  const dir=process.env.ATM_CHAT_TEST_SCREENSHOTS;
  if(dir) {await frame(page);await page.screenshot({path:join(dir,`${width}-${state}.png`)});}
};

const phone={viewport:{width:390,height:844},isMobile:true,hasTouch:true};
const headerViewport=width=>({viewport:{width,height:915},isMobile:width===412,hasTouch:width===412});
const focusOutline=locator=>locator.evaluate(b=>b===document.activeElement&&getComputedStyle(b).outlineStyle!=='none');

test.each([412,1280])('conversation header opens from either line at %ipx without a pill or wrapping',width=>withChat(browser,async(page,server)=>{
  const id='field-station-handover';
  server.fake.addChannel(id,'direct',['owner','aurora-field-station/observation-coordinator',
    'aurora-field-station/environmental-monitoring-officer','aurora-field-station/overnight-expedition-lead']);
  const post=server.fake.inject(id,'A synthetic handover');
  await openChannel(page,server,id);await waitForPost(page,post.id);await frame(page);
  const header=page.locator('.channel header'), title=header.locator('#channel-title'), subtitle=header.locator('#channel-people');
  const launcher=header.getByRole('button',{name:'Details for aurora-field-station observation-coordinator and aurora-field-station environmental-monitoring-officer and aurora-field-station overnight-expedition-lead',exact:true});
  expect.soft(await header.getByRole('button',{name:'Details',exact:true}).count()).toBe(0);
  expect.soft((await header.boundingBox()).height).toBeLessThan(70);
  expect(await launcher.count()).toBe(1);
  expect(await launcher.getAttribute('aria-expanded')).toBe('false');
  expect(await launcher.getAttribute('aria-controls')).toBe('details');
  expect(await focusOutline(launcher)).toBe(false);
  for(const line of [title,subtitle]) {
    expect(await line.evaluate(el=>el.scrollHeight===el.clientHeight&&getComputedStyle(el).textOverflow==='ellipsis')).toBe(true);
    if(width===412||line===title) expect(await line.evaluate(el=>el.scrollWidth>el.clientWidth)).toBe(true);
  }
  expect(await header.evaluate(h=>h.scrollWidth===h.clientWidth)).toBe(true);
  expect(await header.getByText('Live',{exact:true}).isVisible()).toBe(true);
  async function hit(line) {
    // Hit the displayed text's area, not the launcher's DOM node.
    const {x,y,width:w,height:h}=await line.boundingBox();
    if(width===412) await page.touchscreen.tap(x+w/2,y+h/2);else await page.mouse.click(x+w/2,y+h/2);
  }
  for(const line of [title,subtitle]) {
    await hit(line);await details(page).waitFor();await pressed(page,'Files');
    if(width===412) await details(page).getByRole('button',{name:'Back',exact:true}).tap();
    else {
      expect(await launcher.getAttribute('aria-expanded')).toBe('true');
      await hit(line);
    }
    await details(page).waitFor({state:'hidden'});
    expect(await launcher.evaluate(b=>b===document.activeElement)).toBe(true);
    expect(await launcher.getAttribute('aria-expanded')).toBe('false');
    expect(await focusOutline(launcher)).toBe(false);
  }
  if(width===412) {
    await header.getByRole('button',{name:'Back',exact:true}).tap();
    await page.locator('#app[data-pane=home]').waitFor();
    expect(await details(page).isVisible()).toBe(false);
  }
},headerViewport(width)));

test.each([412,1280])('conversation header regains visible keyboard focus after Escape at %ipx',width=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  // This also opens the original pill so RED reaches the Escape behavior.
  const launcher=page.locator('.channel header').getByRole('button',{name:/^Details(?:$| for )/});
  await launcher.press('Enter');await details(page).waitFor();
  expect(await tab(page,'Files').evaluate(b=>b===document.activeElement)).toBe(true);
  await page.keyboard.press('Escape');
  await details(page).waitFor({state:'hidden',timeout:5000});
  expect(await focusOutline(launcher)).toBe(true);
  expect(await toggle(page).evaluate(b=>b===document.activeElement)).toBe(true);
  if(width>412) {
    await launcher.press('Space');await details(page).waitFor();
    await page.locator('.channel header').getByText('Live',{exact:true}).click();
    expect(await details(page).isVisible()).toBe(true);
    await page.keyboard.press('Escape');
    await details(page).waitFor({state:'hidden',timeout:5000});
    expect(await focusOutline(launcher)).toBe(true);
  }
},headerViewport(width)));

test.each(['Save','Cancel'])('Escape preserves an inline edit until %s, then closes Details',finish=>withChat(browser,async(page,server)=>{
  const own=server.fake.inject('demo','Original message',{author:'owner'});
  await openChannel(page,server);const row=await waitForPost(page,own.id);await enter(page);
  await row.getByRole('button',{name:'Message actions'}).press('Enter');
  await page.getByRole('dialog').getByRole('button',{name:'Edit',exact:true}).click();
  const editor=row.getByRole('textbox',{name:'Edit message'});
  await editor.fill('Unsaved revision');await editor.press('Escape');
  expect(await details(page).isVisible()).toBe(true);
  expect(await editor.evaluate(el=>el===document.activeElement)).toBe(true);
  expect(await editor.inputValue()).toBe('Unsaved revision');
  await row.getByRole('button',{name:finish,exact:true}).click();
  await row.getByText(finish==='Save'?'Unsaved revision':'Original message',{exact:true}).waitFor();
  await page.locator('#channel-form textarea').press('Escape');await dom(page,'#app[data-pane=channel]');
  expect(await toggle(page).evaluate(el=>el===document.activeElement)).toBe(true);
},headerViewport(1280)));

test('details_pages_and_opens_existing_attachments',()=>withChat(browser,async(page,server)=>{
  const old=server.fake.inject('demo','An older report',{attachments:[prefix+'older.txt']});
  // The first older page contains conversations but no attachments.
  for(let i=0;i<104;i++) server.fake.inject('demo',`History padding ${i}`);
  const root=server.fake.inject('demo','Release notes',{attachments:[prefix+'release.md',prefix+'pond.gif','cached.txt']});
  server.fake.inject('demo','In chat and in a thread',{thread:root.id,also_in_chat:true,attachments:[prefix+'shared.txt']});
  const reply=server.fake.inject('demo','Only in this thread',{thread:root.id,attachments:[prefix+'reply.txt']});
  server.fake.inject('demo','Legacy delivery',{legacy:true,attachments:[prefix+'legacy.txt']});
  server.fake.inject('demo/lead+owner','Elsewhere',{attachments:[prefix+'private.txt']});
  server.control.http=(req,res)=>{
    const [name,thumb]=requestFile(req,server);
    if(!name) return false;
    if(name==='denied.txt'||name==='gone.txt'||name==='broken.gif'&&thumb) res.writeHead(name==='denied.txt'?403:404).end();
    else if(name.endsWith('.gif')) send(res,req,gif,'image/gif',name==='oversize.gif'&&req.method==='HEAD'?1024*1024+1:undefined);
    else send(res,req,name==='release.md'?markdown:'Fixture file');
    return true;
  };
  await openChannel(page,server);
  await waitForPost(page,root.id);
  await openThread(page,root.id);await waitForPost(page,reply.id,'replies');
  await page.locator('#thread-back').click();await dom(page,'#app[data-pane=channel]');
  const beforeEnter=fileRequests(server).length;
  await enter(page);await pressed(page,'Files');
  const broken=page.waitForResponse(r=>r.status()===404&&r.url().includes('broken.gif&thumb=1'));
  server.fake.inject('demo','Unavailable previews',{attachments:[prefix+'oversize.gif',prefix+'broken.gif',prefix+'denied.txt',prefix+'gone.txt']});
  expect(await page.locator('#channel-log').isVisible()).toBe(false);
  expect(await documentFile(page,'private.txt').count()).toBe(0);
  expect(await documentFile(page,'shared.txt').count()).toBe(1);
  expect(await documentFile(page,'reply.txt').count()).toBe(1);
  expect(await documentFile(page,'legacy.txt').count()).toBe(1);
  await details(page).getByText('On the computer only',{exact:false}).first().waitFor();
  expect(await documentFile(page,'cached.txt').evaluate(n=>n.parentElement.textContent)).toContain('On the computer only');
  const cachedURL=fileRequests(server).some(r=>r.path.endsWith('cached.txt'));
  expect(cachedURL).toBe(false);
  for(const [file,status] of [['denied.txt','On the computer only'],['gone.txt','No longer there']]) {
    const locator=details(page).getByRole('button',{name:new RegExp(file+' .*'+status)});
    await locator.waitFor();expect(await locator.isDisabled()).toBe(true);
  }
  await details(page).getByRole('button',{name:/^release\.md Markdown · 2 KiB · lead/}).click();
  await viewer(page).getByText('The sealed checks passed.',{exact:true}).waitFor();
  expect(await viewer(page).getAttribute('aria-label')).toBe('release.md');
  await page.keyboard.press('Escape');await viewer(page).waitFor({state:'hidden'});
  expect(await details(page).isVisible()).toBe(true);
  await details(page).getByRole('button',{name:/^pond\.gif/}).click();
  await viewer(page).getByRole('img',{name:'pond.gif'}).waitFor({state:'visible'});
  await viewer(page).getByRole('button',{name:'Back to Files'}).click();
  await broken;
  const previewLoads=fileRequests(server).slice(beforeEnter).filter(r=>r.method==='GET'&&/oversize|broken|denied|gone/.test(r.path));
  expect(previewLoads).toEqual([{method:'GET',path:prefix+'broken.gif',thumb:'1'}]);

  const seenOlder=()=>channelFrames(server,'history').filter(f=>f.params.before).map(f=>f.params.before);
  const beforePaging=seenOlder().length;
  const firstPage=Promise.withResolvers();
  const call=server.fake.call;
  server.fake.call=(method,params)=>{
    const result=call(method,params);
    if(method==='channel.history'&&params.before) firstPage.resolve(result);
    return result;
  };
  await older(page).evaluate(b=>{b.click();b.click();});
  const first=await firstPage.promise;
  expect(first).toMatchObject({more:true});
  expect(first.posts.every(p=>!p.attachments.length)).toBe(true);
  await frame(page);
  expect(seenOlder().slice(beforePaging)).toHaveLength(1);
  expect(await older(page).isEnabled()).toBe(true);
  await older(page).click();await documentFile(page,'older.txt').waitFor();
  expect(seenOlder().at(-1)).not.toBe(seenOlder().at(-2));
  expect(Number(seenOlder().at(-1).slice(1))).toBeGreaterThan(Number(old.id.slice(1)));
  await older(page).click();await older(page).waitFor({state:'hidden'});
  expect(seenOlder().slice(beforePaging)).toHaveLength(3);
},phone));

test('Files includes the older root of a loaded thread without more thread reads',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Older thread root',{attachments:[prefix+'older-root.txt']});
  const reply=server.fake.inject('demo','Separate loaded reply',{thread:root.id,attachments:[prefix+'thread-reply.txt']});
  for(let i=0;i<54;i++) server.fake.inject('demo',`Newer channel post ${i}`);
  const last=server.fake.inject('demo','End of the main window');
  // An unread jump would otherwise load older pages independently of opening the thread.
  server.fake.call('channel.seen',{channel:'demo',through:last.id});
  server.control.http=(req,res)=>{
    if(!requestFile(req,server).length) return false;
    send(res,req,'Fixture document');return true;
  };
  await page.goto(`${server.origin}/#c=demo&t=${root.id}`);
  await dom(page,'#app[data-pane=thread]');
  for(const [post,file] of [[root,'older-root.txt'],[reply,'thread-reply.txt']]) {
    const item=await waitForPost(page,post.id,'replies');
    await item.getByRole('button',{name:new RegExp(`^${file}`)}).waitFor();
  }
  await page.locator('#thread-back').click();await dom(page,'#app[data-pane=channel]');
  await waitForPost(page,last.id);
  expect(await page.locator(`#posts [data-post-id="${root.id}"]`).count()).toBe(0);
  const reads=()=>channelFrames(server,'history').filter(f=>f.params.thread);
  const before=reads();
  expect(before.map(f=>f.params)).toContainEqual({channel:'demo',thread:root.id,limit:1});
  await enter(page);await frame(page);
  expect.soft(await documentFile(page,'older-root.txt').count()).toBe(1);
  expect(await documentFile(page,'thread-reply.txt').count()).toBe(1);
  expect(reads()).toEqual(before);
},phone));

test('checks only visible Files rows, with at most two active HEADs',()=>withChat(browser,async(page,server)=>{
  const held=[], two=Promise.withResolvers(), batches=Array.from({length:30},(_,i)=>`${prefix}checked-${i}.gif`);
  let checking=0, maxChecking=0, pause=true;
  server.control.http=(req,res)=>{
    const [name,thumb]=requestFile(req,server);
    if(!name) return false;
    if(req.method==='HEAD') {
      checking++;maxChecking=Math.max(maxChecking,checking);
      const finish=()=>{checking--;send(res,req,gif,'image/gif',1024*1024+1);};
      if(pause) {held.push(finish);if(held.length===2) two.resolve();} else finish();
    } else if(thumb) res.writeHead(404).end();
    else send(res,req,gif,'image/gif');
    return true;
  };
  await openChannel(page,server);await enter(page);
  try {
    // The channel log is hidden; only Details may schedule these new attachment checks.
    server.fake.inject('demo','A batch of photos',{attachments:batches});
    await two.promise;await frame(page);
    expect(held).toHaveLength(2);
    expect(await details(page).locator('#details-photos [data-scroll-id]').count()).toBe(24);
    expect(await details(page).getByText('30',{exact:true}).isVisible()).toBe(true);
    expect(await documentFile(page,'checked-29.gif').count()).toBe(0);
    const cursors=()=>channelFrames(server,'history').filter(f=>f.params.before).length;
    const historyBefore=cursors();
    pause=false;held.splice(0).forEach(release=>release());
    await older(page).click();await documentFile(page,'checked-29.gif').waitFor();
    await frame(page);
    expect(cursors()).toBe(historyBefore);
    expect(maxChecking).toBe(2);
    expect(fileRequests(server).filter(r=>r.path.startsWith(prefix)).every(r=>r.method==='HEAD')).toBe(true);
  } finally {held.splice(0).forEach(release=>release());}
},phone));

// Hold only fixture thumbnails. HEAD is a real, promptly completed HTTP response.
function heldThumbnails(server) {
  const jobs=[], waiters=new Map(), pending=new Set();
  let peak=0;
  server.control.http=(req,res)=>{
    const [name,thumb]=requestFile(req,server);
    if(!name?.startsWith('held-')) return false;
    if(req.method==='HEAD'||!thumb) send(res,req,gif,'image/gif');
    else {
      const job={name,canceled:false,release(ok=true){
        if(res.destroyed||res.writableEnded) return;
        if(ok) send(res,req,gif,'image/gif');else res.writeHead(404).end();
      }};
      pending.add(job);peak=Math.max(peak,pending.size);
      res.once('close',()=>{job.canceled=!res.writableFinished;pending.delete(job);});
      const index=jobs.push(job)-1;waiters.get(index)?.(job);waiters.delete(index);
    }
    return true;
  };
  return {pending,peak:()=>peak,at:i=>jobs[i]??new Promise(done=>waiters.set(i,done)),
    finish:()=>jobs.forEach(job=>job.release())};
}
const heldPhotos=(server,from,count)=>server.fake.inject('demo','Small fixture photos',{
  attachments:Array.from({length:count},(_,i)=>`${prefix}held-${from+i}.gif`),
});

test('thumbnail GETs share the two Files jobs through success and error',()=>withChat(browser,async(page,server)=>{
  const held=heldThumbnails(server);
  await openChannel(page,server);await enter(page);
  try {
    heldPhotos(server,0,6);
    for(let i=0;i<6;i++) {
      const job=await held.at(i);
      if(i<5) await held.at(i+1);
      await frame(page);
      expect.soft(held.pending.size,`while holding thumbnail ${i+1}`).toBe(i<5?2:1);
      job.release(i>0); // A failed thumbnail must also free a slot.
    }
    await page.waitForFunction(()=>[...document.querySelectorAll('#details-photos img')].filter(n=>n.complete&&n.naturalWidth).length===5);
    expect(held.peak()).toBe(2);
  } finally {held.finish();}
},phone));

test('leaving Files cancels held thumbnails so the next Files rows can use the slots',()=>withChat(browser,async(page,server)=>{
  const held=heldThumbnails(server);
  await openChannel(page,server);await enter(page);
  try {
    heldPhotos(server,0,2);
    const first=[await held.at(0),await held.at(1)];
    await tab(page,'Members').click();await pressed(page,'Members');
    heldPhotos(server,2,2);
    await tab(page,'Files').click();await pressed(page,'Files');
    const next=[await held.at(2),await held.at(3)];
    expect(first.map(job=>job.canceled)).toEqual([true,true]);
    expect(next.map(job=>job.name).sort()).toEqual(['held-2.gif','held-3.gif']);
    expect(held.peak()).toBe(2);
  } finally {held.finish();}
},phone));

test('details_back_and_thread_takeover_preserve_draft',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Current thread');
  server.fake.inject('demo','A reply',{thread:root.id});
  await openChannel(page,server);await waitForPost(page,root.id);
  const input=page.locator('#channel-form textarea');
  await input.fill('An unfinished draft');
  await input.evaluate(el=>el.setSelectionRange(3,13));
  const draft=()=>input.evaluate(el=>[el.value,el.selectionStart,el.selectionEnd]);
  await enter(page);
  expect(await page.locator('#channel-log').isVisible()).toBe(false);
  expect(await input.isVisible()).toBe(false);
  expect(await details(page).getByRole('heading',{name:'#demo'}).isVisible()).toBe(true);
  expect(await details(page).getByText('Channel details',{exact:true}).isVisible()).toBe(true);
  const unread=server.fake.inject('demo','New while browsing',{attachments:[prefix+'unread.txt']});
  await documentFile(page,'unread.txt').waitFor();await frame(page);
  expect(channelFrames(server,'seen').some(f=>f.params.through===unread.id)).toBe(false);
  await tab(page,'Members').click();await pressed(page,'Members');
  expect(await details(page).getByText('worker',{exact:true}).isVisible()).toBe(true);
  expect(await tab(page,'Members').evaluate(b=>b===document.activeElement)).toBe(true);
  const fit=()=>page.evaluate(()=>document.documentElement.scrollWidth===document.documentElement.clientWidth);
  expect(await fit()).toBe(true);
  await page.goBack();await dom(page,'#app[data-pane=channel]');
  expect(await toggle(page).evaluate(b=>b===document.activeElement)).toBe(true);
  expect(await draft()).toEqual(['An unfinished draft',3,13]);
  await page.goForward();await settleTab(page,'Members');
  await page.setViewportSize({width:1280,height:800});await frame(page);
  expect(await input.isVisible()).toBe(true);
  expect(await draft()).toEqual(['An unfinished draft',3,13]);
  expect((await details(page).boundingBox()).width).toBeCloseTo(358.4,0);
  expect(await fit()).toBe(true);
  await openThread(page,root.id);
  expect(await details(page).isVisible()).toBe(false);
  expect(await toggle(page).count()).toBe(0);
  expect(await page.locator('#thread-log').isVisible()).toBe(true);
  expect(await draft()).toEqual(['An unfinished draft',3,13]);
  await page.getByRole('button',{name:'Close thread',exact:true}).click();await settleTab(page,'Members');
  expect(await tab(page,'Members').evaluate(b=>b===document.activeElement)).toBe(true);
  expect(await draft()).toEqual(['An unfinished draft',3,13]);
  await toggle(page).click();await dom(page,'#app[data-pane=channel]');
  expect(await page.locator('.channel').evaluate(el=>el.getBoundingClientRect().right)).toBe(1280);
  expect(await fit()).toBe(true);
},phone));

test('restores the launcher after desktop Back to Home',()=>withChat(browser,async(page,server)=>{
  await page.goto(server.origin);await dom(page,'#app[data-phase=live] #channels [aria-current="true"]');
  await enter(page);await tab(page,'Members').click();
  await page.goBack();await dom(page,'#app[data-pane=home]');
  expect(await toggle(page).evaluate(b=>document.activeElement===b)).toBe(true);
  expect(await details(page).isVisible()).toBe(false);
},{viewport:{width:1280,height:800}}));

test('drops an outstanding thumbnail check on identity refusal',()=>withChat(browser,async(page,server)=>{
  const arrived=Promise.withResolvers();
  server.control.http=(req,res)=>{
    const [name]=requestFile(req,server);
    if(name!=='late.gif') return false;
    if(req.method==='HEAD') arrived.resolve(()=>{if(!res.destroyed) send(res,req,gif,'image/gif');});
    else send(res,req,gif,'image/gif');
    return true;
  };
  await openChannel(page,server);await enter(page);
  server.fake.inject('demo','A delayed photo',{attachments:[prefix+'late.gif']});
  const release=await arrived.promise;
  try {
    server.control.health='identity';server.control.blocked=true;server.disconnect();
    await dom(page,'#app[data-phase=identity]');
    release();await frame(page);
    expect(await details(page).isVisible()).toBe(false);
    expect(await documentFile(page,'late.gif').count()).toBe(0);
    expect(fileRequests(server).filter(r=>r.path.endsWith('late.gif')).map(r=>r.method)).toEqual(['HEAD']);
  } finally {release();}
},phone));

// Sealed synthetic images for visual review; no personal photos or external assets.
async function landscapes(page) {
  return page.evaluate(()=>Array.from({length:6},(_,i)=>{
    const canvas=document.createElement('canvas');canvas.width=canvas.height=240;
    const c=canvas.getContext('2d'), hue=197+i*28;
    const sky=c.createLinearGradient(0,0,0,180);
    sky.addColorStop(0,`hsl(${hue} 65% 32%)`);sky.addColorStop(1,`hsl(${hue-18} 75% 74%)`);
    c.fillStyle=sky;c.fillRect(0,0,240,240);
    c.fillStyle='#fff2b8';c.beginPath();c.arc(50+i*23,70+i*5,17+i,0,Math.PI*2);c.fill();
    for(let ridge=0;ridge<4;ridge++) {
      c.fillStyle=`hsl(${hue+ridge*14} ${35+ridge*5}% ${55-ridge*10}%)`;
      c.beginPath();c.moveTo(0,210);
      for(let x=0;x<=240;x+=30) c.lineTo(x,125+ridge*24+20*Math.sin(x/37+2*i+ridge));
      c.lineTo(240,240);c.lineTo(0,240);c.fill();
    }
    return canvas.toDataURL('image/png').split(',')[1];
  }));
}

test.each([[412,915],[1897,1080]])('Details matches the two layouts at %ipx', (width,height)=>withChat(browser,async(page,server)=>{
  const names=['Estuary','North ridge','Blue hour','Tidal flats','Sunset','Harbor'];
  const images=new Map((await landscapes(page)).map((b,i)=>[names[i]+'.png',Buffer.from(b,'base64')]));
  const paths=[...images.keys()].map(n=>prefix+n);
  server.fake.inject('demo','Release checklist, capture and review notes.',{attachments:[prefix+'release-verify.txt',prefix+'handover.pdf']});
  server.fake.inject('demo','Release notes and six fixture photos.',{author:'demo/worker',attachments:[prefix+'release-notes.md',...paths]});
  server.control.http=(req,res)=>{
    const [name]=requestFile(req,server);
    if(!name) return false;
    send(res,req,images.get(name)??markdown,images.has(name)?'image/png':name.endsWith('.pdf')?'application/pdf':undefined);
    return true;
  };
  await openChannel(page,server);await enter(page);
  const grid=details(page).locator('#details-photos');
  const columns=width<600?3:4;
  expect(await grid.evaluate(el=>getComputedStyle(el).gridTemplateColumns.split(' ').length)).toBe(columns);
  expect(await tab(page,'Files').evaluate(el=>el.offsetHeight)).toBeGreaterThanOrEqual(44);
  await page.waitForFunction(()=>[...document.querySelectorAll('#details-photos img')].filter(n=>n.complete&&n.naturalWidth).length===6);
  await snapshot(page,width,'files');
  await tab(page,'Dashboard').click();await pressed(page,'Dashboard');
  expect(await details(page).locator('iframe').count()).toBe(0);
  await details(page).getByText('No pages published yet.',{exact:true}).waitFor();
  await tab(page,'Members').click();await snapshot(page,width,'members');
  await tab(page,'Files').click();
  await details(page).getByRole('button',{name:/^release-notes\.md/}).click();
  await viewer(page).getByText('The sealed checks passed.',{exact:true}).waitFor();
  await snapshot(page,width,'markdown');
},{viewport:{width,height},isMobile:width<600,hasTouch:width<600}));
