import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { rig } from './rig.mjs';
import { dom, openChannel, openThread, postSelector, waitForPost, withChat } from './message-rig.mjs';

let browser, server;
beforeAll(async()=>{
  const {chromium}=await import(pathToFileURL(process.env.ATM_CHAT_TEST_PLAYWRIGHT));
  server=await rig(resolve(process.env.ATM_CHAT_TEST_DIST ?? 'dist'));
  browser=await chromium.launch({args:['--disable-background-networking','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']});
});
afterAll(async()=>{
  try {await browser?.close();} finally {await server?.close();}
});

test.each(['Enter','Space'])('keyboard arrow submit with %s keeps focus in the composer after the receipt',async key=>{
  const context=await browser.newContext({viewport:{width:840,height:760}});
  try {
    const page=await context.newPage();
    if(!await page.evaluate(()=>navigator.onLine)) {
      const cdp=await context.newCDPSession(page);
      await cdp.send('Network.overrideNetworkState',{offline:false,latency:0,downloadThroughput:-1,uploadThroughput:-1});
    }
    await page.goto(server.origin);
    const channel='#app[data-phase=live] #channels [data-channel="demo"]';
    await page.evaluate(selector=>new Promise(done=>{
      const observer=new MutationObserver(check);
      function check(){if(document.querySelector(selector)) {observer.disconnect();done();}}
      observer.observe(document,{attributes:true,childList:true,subtree:true});check();
    }),channel);
    await page.locator(channel).click();
    const draft=`Keyboard arrow submit via ${key}`;
    const input=page.locator('#channel-form textarea'), arrow=page.locator('#channel-form button[type=submit]');
    await input.fill(draft);await page.keyboard.press('Tab');
    expect(await arrow.evaluate(b=>b===document.activeElement)).toBe(true);
    await page.keyboard.press(key);

    const focus=await page.evaluate(text=>new Promise(done=>{
      const form=document.getElementById('channel-form'), input=form.querySelector('textarea');
      const observer=new MutationObserver(check);
      function check(){
        if(input.readOnly||input.value||![...document.querySelectorAll('#posts .body')].some(p=>p.textContent===text)) return;
        observer.disconnect();requestAnimationFrame(()=>done({inComposer:form.contains(document.activeElement),tag:document.activeElement.tagName}));
      }
      observer.observe(document.getElementById('app'),{attributes:true,childList:true,subtree:true});check();
    }),draft);
    expect(focus).toEqual({inComposer:true,tag:'TEXTAREA'});
  } finally {await context.close();}
});

const desktop={viewport:{width:1440,height:900}};
const phone={viewport:{width:412,height:915},hasTouch:true,isMobile:true};
const selected=pane=>`#app[data-pane="${pane}"]`;
const item=id=>`#app[data-phase="live"] #channels [data-channel="${id}"]`;
const input=(page,pane)=>page.locator(`#${pane}-form textarea`);
const focused=locator=>locator.evaluate(el=>el===document.activeElement);
const thread=(server,channel='demo')=>{
  const root=server.fake.inject(channel,'Composer focus root');
  server.fake.inject(channel,'Composer focus reply',{thread:root.id});
  return root.id;
};

test('a desktop focuses on channel changes, not incoming messages',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  expect(await page.evaluate(()=>matchMedia('(pointer: fine)').matches)).toBe(true);
  expect.soft(await focused(input(page,'channel')),'after opening from Home').toBe(true);
  const other='demo/lead+owner';
  await page.locator(item(other)).click();
  await dom(page,`${item(other)}[aria-current="true"]`);
  expect.soft(await focused(input(page,'channel')),'after switching channels').toBe(true);

  const title=page.locator('#channel-title');await title.focus();
  const post=server.fake.inject(other,'Incoming while the heading has focus');
  await waitForPost(page,post.id);
  expect(await focused(title)).toBe(true);
},desktop));

test.each(['reply count','message actions'])('a desktop focuses the thread input after opening from %s',entry=>withChat(browser,async(page,server)=>{
  const root=thread(server);
  await openChannel(page,server);
  if(entry==='reply count') await openThread(page,root);
  else {
    await dom(page,postSelector(root));
    await page.locator(`${postSelector(root)} > .message-trigger`).press('Enter');
    await page.getByRole('dialog',{name:'Message actions'}).getByRole('button',{name:'Reply in thread'}).click();
  }
  await dom(page,`${selected('thread')} #thread-form:not([hidden])`);
  expect(await focused(input(page,'thread'))).toBe(true);
},desktop));

test('closing a desktop thread returns the cursor to the channel draft',()=>withChat(browser,async(page,server)=>{
  const root=thread(server);
  await openChannel(page,server);
  const draft=input(page,'channel');
  await draft.fill('Channel draft');
  await draft.press('Home');await draft.press('Shift+ArrowRight');
  await openThread(page,root);
  await page.locator('#thread-back').click();
  await dom(page,selected('channel'));
  expect(await draft.evaluate(el=>[el===document.activeElement,el.value,el.selectionStart,el.selectionEnd])).toEqual([true,'Channel draft',0,1]);
},desktop));

test('closing a desktop thread opened from Home returns typing to the visible channel',()=>withChat(browser,async(page,server)=>{
  const root=thread(server);
  await page.goto(server.origin);
  await dom(page,`${selected('home')}[data-phase="live"] #channel-form:not([hidden])`);
  const draft=input(page,'channel');
  expect(await focused(draft)).toBe(false);
  await openThread(page,root);
  await page.getByRole('button',{name:'Close thread'}).click();
  await dom(page,selected('home'));
  expect(await draft.isVisible()).toBe(true);
  await page.keyboard.press('x');
  expect(await draft.inputValue()).toBe('x');
},desktop));

test('a desktop focuses the headings in a read-only conversation and thread',()=>withChat(browser,async(page,server)=>{
  const channel='demo/lead+demo/worker', root=thread(server,channel);
  await page.goto(server.origin);
  await dom(page,item(channel));
  await page.getByText('Behind the scenes · #demo',{exact:true}).click();
  await page.locator(item(channel)).click();
  await dom(page,`${selected('channel')} #channel-readonly:not([hidden])`);
  expect.soft(await focused(page.locator('#channel-title'))).toBe(true);
  await openThread(page,root);
  await dom(page,`${selected('thread')} #thread-readonly:not([hidden])`);
  expect(await focused(page.locator('#thread-title'))).toBe(true);
},desktop));

test('tapping into and out of a conversation thread on a phone does not focus a composer',()=>withChat(browser,async(page,server)=>{
  const root=thread(server);
  await page.goto(server.origin);
  expect(await page.evaluate(()=>matchMedia('(pointer: coarse)').matches)).toBe(true);
  await dom(page,item('demo'));
  await page.locator(item('demo')).tap();
  await dom(page,`${selected('channel')} #channel-form:not([hidden])`);
  expect(await focused(input(page,'channel'))).toBe(false);

  const reply=`${postSelector(root)} .reply-count`;
  await dom(page,reply);await page.locator(reply).tap();
  await dom(page,`${selected('thread')} #thread-form:not([hidden])`);
  expect(await focused(input(page,'thread'))).toBe(false);

  await page.locator('#thread-back').tap();
  await dom(page,selected('channel'));
  expect(await focused(input(page,'channel'))).toBe(false);
},phone));
