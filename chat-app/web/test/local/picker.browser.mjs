import {mkdirSync} from 'node:fs';
import {join,resolve} from 'node:path';
import {afterAll,beforeAll,expect,it} from 'vitest';
import {dom,frame,launch,openChannel,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const recipient='learning/subject-tutor', direct=`${recipient}+owner`, body='Can we start with chapter two?';
const nav=page=>page.locator('#channels');
const item=(page,id)=>nav(page).locator(`[data-channel="${id}"]`);
const open=page=>page.getByRole('button',{name:/New message/});
const dialog=page=>page.getByRole('dialog',{name:'New message or jump to'});
const search=page=>dialog(page).getByRole('combobox');
const choice=(page,id)=>dialog(page).getByRole('option',{name:new RegExp(id)});
const draft=page=>page.locator('#channel-form textarea');
const active=loc=>loc.evaluate(node=>node===document.activeElement);
const plain=page=>dom(page,'#app[data-phase="live"]');
async function shot(page,name,width) {
  const dir=process.env.ATM_CHAT_TEST_SHOTS;
  if(dir){mkdirSync(dir,{recursive:true});await frame(page);await page.screenshot({path:join(dir,`${name}-${width}.png`)});}
}

it.each([412,1897])('keeps Home quiet and first contact local until Send at %i px',width=>withChat(browser,async(page,server)=>{
  server.fake.directory();await page.goto(server.origin);await plain(page);await frame(page);
  expect(await nav(page).locator('h2').count()).toBe(0);
  const first='demo/subject-tutor+owner';
  expect(await nav(page).locator('button[data-channel]:visible').evaluateAll(rows=>rows.map(row=>row.dataset.channel)))
    .toEqual([first,'demo','owner+system','demo/lead+owner','demo/chief+owner','learning']);
  expect(await item(page,first).locator('.badge').textContent()).toBe('1');
  expect(await item(page,first).evaluate(node=>getComputedStyle(node).fontWeight)).toBe('700');
  expect(await nav(page).locator('details[open]').count()).toBe(0);
  expect(await open(page).count()).toBe(1);
  await shot(page,'home',width);
  const from=server.frames.length;
  await open(page).click();await search(page).fill('nobody has this job');
  await dialog(page).getByText(/No matches.*nobody has this job/).waitFor();
  await search(page).fill('SuBjEcT tutor');
  await choice(page,recipient).waitFor();
  expect(await dialog(page).getByRole('option').count()).toBe(2);
  expect(await choice(page,'demo/subject-tutor').textContent()).toMatch(/Down.*demo\/subject-tutor.*Open DM/i);
  expect(await choice(page,recipient).textContent()).toMatch(/Ready.*learning\/subject-tutor.*Message person/i);
  await search(page).fill('tutor');await search(page).press('ArrowDown');
  expect(await choice(page,recipient).getAttribute('aria-selected')).toBe('true');
  await shot(page,'picker',width);
  await search(page).dispatchEvent('keydown',{key:'Enter',isComposing:true,bubbles:true,cancelable:true});
  expect(await dialog(page).isVisible()).toBe(true);
  await search(page).press('Enter');
  await page.getByText(`To: ${recipient}`,{exact:true}).waitFor();
  expect(await draft(page).inputValue()).toBe('');
  expect(await active(draft(page))).toBe(width===1897);
  expect(await item(page,direct).count()).toBe(0);
  expect(server.frames.slice(from).map(f=>f.method??f.type)).toEqual(['agent.list']);
  expect(server.http.filter(r=>/subscription|notify/.test(r.url)&&r.method!=='GET')).toEqual([]);
  await draft(page).fill(body);await shot(page,'before-send',width);
  await page.goBack();await dom(page,'#app[data-pane="home"]');
  expect(await item(page,direct).count()).toBe(0);
  await open(page).click();await search(page).fill(recipient);await choice(page,recipient).click();
  expect(await draft(page).inputValue()).toBe(body);
  await page.locator('#channel-form button[type=submit]').click();
  await page.locator(`#posts [data-post-id]`,{hasText:body}).waitFor();
  expect(await item(page,direct).count()).toBe(1);
  expect(await nav(page).locator('button[data-channel]').first().getAttribute('data-channel')).toBe(direct);
  expect(await page.locator('#posts .body',{hasText:body}).count()).toBe(1);
  expect(await draft(page).inputValue()).toBe('');
  expect(server.frames.filter(f=>f.method==='channel.post').map(f=>f.params)).toEqual([{to:recipient,body,client_key:expect.any(String)}]);
  await shot(page,'after-send',width);
},{viewport:{width,height:width===412?915:1100},hasTouch:width===412}));

it('closes on Escape and a mobile close request without losing the draft; lists cached channels offline',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);await page.getByText(/Shared project conversation/).waitFor();
  await draft(page).fill('Room draft');
  const phase=page.locator('#app');
  await open(page).click();await search(page).press('Escape');
  expect(await active(open(page))).toBe(true);
  expect(await draft(page).inputValue()).toBe('Room draft');
  await open(page).click();await dialog(page).evaluate(d=>d.requestClose());await dialog(page).waitFor({state:'hidden'});
  expect(await active(open(page))).toBe(true);
  expect(await phase.getAttribute('data-pane')).toBe('channel');
  await page.context().setOffline(true);await dom(page,'#app[data-phase="offline"]');
  await open(page).click();await dialog(page).getByRole('button',{name:'Retry'}).waitFor();
  await search(page).fill('demo/worker');
  const ro=dialog(page).getByRole('option',{name:/demo\/lead \+ demo\/worker.*Read only/i});
  await ro.click();await page.getByText('This conversation is read only.',{exact:true}).first().waitFor();
  expect(await page.locator('#channel-form').isVisible()).toBe(false);
  expect(server.frames.some(f=>f.method==='channel.post')).toBe(false);
},{viewport:{width:1897,height:1100},hasTouch:true}));

it('keeps listed matches after a directory failure; Retry restores the roster without adding Home rows',()=>withChat(browser,async(page,server)=>{
  server.fake.directory();let failed=false;
  await page.routeWebSocket('**/ws',route=>{
    const socket=route.connectToServer(), lookups=new Set();
    route.onMessage(raw=>{
      const f=JSON.parse(String(raw));if(f.method==='agent.list') lookups.add(f.id);socket.send(raw);
    });
    socket.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(lookups.delete(f.id)&&!failed) {
        failed=true;route.send(JSON.stringify({type:'response',id:f.id,error:{code:'unavailable',message:'Directory temporarily unavailable'}}));
      } else route.send(raw);
    });
  });
  await page.goto(server.origin);await plain(page);
  await open(page).click();await search(page).fill('subject tutor');
  const retry=dialog(page).getByRole('button',{name:'Retry'});await retry.waitFor();
  expect(await choice(page,'demo/subject-tutor').count()).toBe(1);
  expect(await choice(page,recipient).count()).toBe(0);
  await retry.click();await choice(page,recipient).waitFor();
  await search(page).fill('quiet');
  expect(await dialog(page).getByRole('option').count()).toBe(40);
  expect(await dialog(page).getByText(/Refine search/).count()).toBe(1);
  await search(page).fill('quiet/seat-96');await choice(page,'quiet/seat-96').waitFor();
  expect(await dialog(page).getByRole('option').count()).toBe(1);
  await search(page).fill('quiet/facilitator');await choice(page,'quiet/facilitator').click();
  expect(await item(page,'quiet/facilitator+owner').count()).toBe(0);
  await draft(page).fill('An already listed lead DM');await page.locator('#channel-form button[type=submit]').click();
  await dom(page,'#posts [data-post-id]');
  expect(server.frames.filter(f=>f.method==='channel.post').map(f=>f.params)).toEqual([
    {channel:'quiet/facilitator+owner',body:'An already listed lead DM',client_key:expect.any(String)},
  ]);
}));

it('shows why a first contact is not sent on Home and offers an explicit retry',()=>withChat(browser,async(page,server)=>{
  const disk='atm-chat-outbox-1', tuple=[`to:${recipient}`,'original-key',body,null,null,null,null,null];
  await page.addInitScript(([key,value])=>localStorage.setItem(key,JSON.stringify([value])),[disk,tuple]);
  await page.goto(server.origin);await plain(page);await frame(page);
  const recovery=page.getByText('1 message not sent',{exact:true});
  expect(await recovery.isVisible()).toBe(true);await recovery.click();
  const parked=page.locator('#side-log article.outbox');
  expect(await parked.getByRole('status').textContent()).toBe('Not sent: recipient unconfirmed');
  expect(await parked.locator('.where').textContent()).toBe(recipient);
  expect(await page.evaluate(key=>JSON.parse(localStorage.getItem(key)??'[]'),disk)).toEqual([[...tuple.slice(0,7),true]]);
  expect(server.frames.filter(f=>f.method==='channel.post')).toEqual([]);
  await parked.getByRole('button',{name:'Message actions'}).press('Enter');
  expect(await page.getByRole('dialog',{name:'Message actions'}).getByRole('button',{name:'Retry'}).isVisible()).toBe(true);
}));

if(process.env.ATM_CHAT_TEST_LEGACY_DIST) it('hands one offline first contact from new to old to new without retargeting',()=>withChat(browser,async(page,server)=>{
  server.fake.directory();
  const context=page.context(), disk='atm-chat-outbox-1';
  const stored=p=>p.evaluate(key=>JSON.parse(localStorage.getItem(key)??'[]'),disk);
  const count=()=>server.frames.filter(f=>f.method==='channel.post').length;
  await page.goto(server.origin);await plain(page);
  await open(page).click();await search(page).fill(recipient);await choice(page,recipient).click();
  await context.setOffline(true);await dom(page,'#app[data-phase="offline"]');
  await draft(page).fill(body);await page.locator('#channel-form button[type=submit]').click();
  const [saved]=await stored(page);expect(saved).toEqual([`to:${recipient}`,expect.any(String),body,null,null,null,null,null]);
  expect(count()).toBe(0);await page.close();

  await context.setOffline(false);server.publish(resolve(process.env.ATM_CHAT_TEST_LEGACY_DIST));
  const legacy=await context.newPage();await legacy.goto(server.origin);await plain(legacy);
  await legacy.waitForFunction(key=>JSON.parse(localStorage.getItem(key)??'[]').at(0)?.at(7)===true,disk);
  expect(await stored(legacy)).toEqual([[...saved.slice(0,7),true]]);expect(count()).toBe(0);
  await legacy.close();

  server.publish(resolve(process.env.ATM_CHAT_TEST_DIST??'dist'));
  const restored=await context.newPage();await restored.goto(server.origin);await plain(restored);
  await open(restored).click();await search(restored).fill(recipient);await choice(restored,recipient).click();
  const parked=restored.locator('#posts article.outbox');
  await parked.getByRole('button',{name:'Message actions'}).press('Enter');
  await restored.getByRole('dialog',{name:'Message actions'}).getByRole('button',{name:'Retry'}).click();
  await dom(restored,'#posts [data-post-id]');
  expect(server.frames.filter(f=>f.method==='channel.post').map(f=>f.params)).toEqual([{to:recipient,body,client_key:saved[1]}]);
  expect(await stored(restored)).toEqual([]);
  expect(await restored.locator('#posts .body',{hasText:body}).count()).toBe(1);
}));
