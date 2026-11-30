import { execFileSync } from 'node:child_process';
import { appendFileSync, cpSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, frame, launch, openChannel, openThread, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const form=(page,kind='channel')=>page.locator(`#${kind}-form`);
const editor=(page,kind)=>form(page,kind).locator('textarea');
const guide=(page,kind)=>form(page,kind).locator('.compose-quote-guide');
const rails=(page,kind)=>guide(page,kind).locator('.compose-quote-line');
const quotes=(page,kind)=>rails(page,kind).allTextContents();
const draftState=el=>el.evaluate(el=>[el.value,el.selectionStart,el.selectionEnd]);
const posts=server=>server.frames.filter(f=>f.method==='channel.post').map(f=>f.params);
const select=(input,start,end)=>input.evaluate((el,[start,end])=>new Promise(done=>{
  el.addEventListener('select',done,{once:true});el.setSelectionRange(start,end);
}),[start,end]);

test('the quote rail tracks native wrapping and scroll without taking touch input',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const input=editor(page), line='> <em>literal</em>\t'+'q'.repeat(94)+' שלום';
  await input.fill(`above\n${line}\nbelow\n\nlast\n`);
  await input.evaluate(el=>{el.scrollTop=0;});await frame(page);
  expect(await quotes(page)).toEqual([line]);
  expect(await guide(page).locator('em').count()).toBe(0);
  expect(await guide(page).getAttribute('aria-hidden')).toBe('true');
  expect(await guide(page).getAttribute('inert')).not.toBeNull();
  const measure=last=>rails(page).evaluate((rail,last)=>{
    const layer=rail.parentElement,input=layer.parentElement.querySelector('textarea');
    const r=rail.getBoundingClientRect(), l=layer.getBoundingClientRect(), t=input.getBoundingClientRect();
    const rowHeight=parseFloat(getComputedStyle(input).lineHeight), bar=getComputedStyle(rail,'::before');
    const x=r.left+1,y=last?r.bottom-rowHeight/2:r.top+rowHeight/2;
    return {x,y,height:r.height,rowHeight,hit:document.elementFromPoint(x,y)===input,
      painted:bar.content!=='none'&&parseFloat(bar.width)>0&&bar.backgroundColor!=='rgba(0, 0, 0, 0)',
      within:y>l.top&&y<l.bottom,clip:Math.abs(t.height-l.height)<=1&&getComputedStyle(layer).overflowY==='hidden',
      widths:[layer.clientWidth,input.clientWidth],scroll:[layer.scrollTop,input.scrollTop]};
  },last);
  const first=await measure(false);
  expect(first.height).toBeGreaterThan(first.rowHeight*2);
  expect(first.widths[0]).toBe(first.widths[1]);
  expect(first).toMatchObject({painted:true,hit:true,within:true,clip:true,scroll:[0,0]});
  await page.touchscreen.tap(first.x,first.y);
  expect((await draftState(input)).slice(1)).toEqual([6,6]);
  expect(await page.locator('dialog.message-sheet[open]').count()).toBe(0);
  await input.evaluate(el=>{el.scrollTop=el.scrollHeight;});await frame(page);
  const last=await measure(true);
  expect(last.scroll[1]).toBeGreaterThan(0);
  expect(Math.abs(last.scroll[0]-last.scroll[1])).toBeLessThanOrEqual(1);
  expect(last).toMatchObject({hit:true,within:true,clip:true});
  await page.touchscreen.tap(last.x,last.y);
  const [,offset]=await draftState(input);
  expect(offset).toBeGreaterThan(6);expect(offset).toBeLessThanOrEqual(6+line.length);
  await page.setViewportSize({width:840,height:730});await frame(page);
  expect((await measure(false)).height).toBeLessThan(first.height);
  await page.emulateMedia({forcedColors:'active'});
  expect(await guide(page).isVisible()).toBe(false);
  expect(await input.inputValue()).toContain(line);
  await page.emulateMedia({forcedColors:'none'});
  await input.fill('>');expect(await quotes(page)).toEqual(['>']);
  await input.press('Backspace');expect(await quotes(page)).toEqual([]);
  expect(await form(page).locator('.compose-placeholder').isVisible()).toBe(true);
},{viewport:{width:344,height:730},hasTouch:true}));

test('a scrolled quote rail paints inside the composer but not across its rounded corners',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const input=editor(page);
  await input.fill('>'+' wrapped quote'.repeat(64));
  await frame(page);
  expect(await input.evaluate(el=>{el.scrollTop=el.scrollHeight/2;return el.scrollTop;})).toBeGreaterThan(0);
  await frame(page);
  const clips=await rails(page).evaluate(rail=>{
    const {top,bottom}=rail.closest('.compose-box').getBoundingClientRect();
    const {left}=rail.getBoundingClientRect(), offset=parseFloat(getComputedStyle(rail,'::before').left);
    const x=Math.floor(left+offset)+1;
    return [Math.ceil(top)+2,Math.floor((top+bottom)/2),Math.floor(bottom)-3]
      .map(y=>({x,y,width:1,height:2}));
  });
  const snap=async()=>{
    const pixels=[];
    for(const clip of clips) pixels.push(await page.screenshot({clip,scale:'css',caret:'hide'}));
    return pixels;
  };
  // Isolate the rail's paint without comparing the rest of the app to a golden image.
  const visible=await snap();
  await guide(page).evaluate(el=>{el.style.visibility='hidden';});
  const hidden=await snap();
  const [top,inside,bottom]=visible.map((image,i)=>!image.equals(hidden[i]));
  expect({top,inside,bottom}).toEqual({top:false,inside:true,bottom:false});
},{viewport:{width:344,height:730},hasTouch:true}));

test('the draft rail matches the width and color of the sent quote bar',()=>withChat(browser,async(page,server)=>{
  server.fake.inject('demo','> Sent quote');
  await openChannel(page,server);
  await editor(page).fill('> Draft quote');
  const sent=await page.locator('#posts .body blockquote').evaluate(el=>{
    const style=getComputedStyle(el);
    return {width:style.borderInlineStartWidth,color:style.borderInlineStartColor};
  });
  const draft=await rails(page).evaluate(el=>{
    const bar=getComputedStyle(el,'::before');
    return {width:bar.inlineSize,color:bar.backgroundColor};
  });
  expect(draft).toEqual(sent);
}));

test('each quote rail aligns with the native wrapped line on a fractional grid track',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  // This Details track wraps the quote in the native editor, but not at the rounded guide width.
  await page.getByRole('button',{name:/^Details for /}).click();await frame(page);
  const input=editor(page), line='>w'+'i'.repeat(119);
  await input.fill((line+'\nplain\n').repeat(4)+'> tail');
  await input.evaluate(el=>{el.scrollTop=0;});await frame(page);
  const {actual,native,fullHeight}=await input.evaluate(el=>{
    const layer=el.parentElement.querySelector('.compose-quote-guide'), box=el.getBoundingClientRect();
    const {paddingTop,paddingBottom}=getComputedStyle(el);
    const padding=parseFloat(paddingTop)+parseFloat(paddingBottom);
    const origin=box.top+parseFloat(paddingTop)-el.scrollTop;
    const actual={height:layer.scrollHeight,edges:Array.from(layer.querySelectorAll('.compose-quote-line'),rail=>{
      const {top,bottom}=rail.getBoundingClientRect();
      return [Math.round(top-origin),Math.round(bottom-origin)];
    })};
    // Measure native prefixes in an uncapped-content probe with the editor's exact width.
    const probe=el.cloneNode(false);
    Object.assign(probe.style,{position:'absolute',inlineSize:`${box.width}px`,
      minBlockSize:'0',blockSize:'0',visibility:'hidden'});
    el.parentElement.append(probe);
    try {
      const lines=el.value.split('\n');let end=0;
      const edges=lines.flatMap((_,i)=>{
        const start=end;
        probe.value=lines.slice(0,i+1).join('\n');end=probe.scrollHeight-padding;
        return i%2===0?[[start,end]]:[];
      });
      return {actual,native:{height:probe.scrollHeight,edges},fullHeight:el.scrollHeight};
    } finally {probe.remove();}
  });
  expect(native.height).toBe(fullHeight);
  const [tailStart,tailEnd]=native.edges.at(-1);
  expect(native.edges[0][1]).toBeGreaterThan(tailEnd-tailStart+1);
  // Compare rail tops and bottoms at the same pixel precision as native scrollHeight.
  expect(actual).toEqual(native);
},{viewport:{width:1311,height:800}}));

test('the guide follows native IME input and undo without taking Enter',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const input=editor(page), original='> saved', composed='> saved日本';
  await input.fill(original);await input.press('Home');await input.press('End');
  const cdp=await page.context().newCDPSession(page);
  await input.evaluate(el=>el.addEventListener('input',e=>{el.dataset.composing=String(e.isComposing);},{once:true}));
  await cdp.send('Input.imeSetComposition',{text:'日本',selectionStart:2,selectionEnd:2});
  await dom(page,'#channel-form textarea[data-composing="true"]');
  expect(await input.inputValue()).toBe(composed);
  expect(await form(page).locator('button[type=submit]').isEnabled()).toBe(true);
  const during=await quotes(page);
  expect(await input.evaluate(el=>el.dispatchEvent(new KeyboardEvent('keydown',{
    key:'Enter',bubbles:true,cancelable:true,isComposing:true,
  })))).toBe(true);
  await cdp.send('Input.insertText',{text:'日本'});
  expect(await draftState(input)).toEqual([composed,9,9]);
  const committed=await quotes(page);
  await input.press('Control+z');
  expect(await input.inputValue()).toBe(original);
  expect(posts(server)).toEqual([]);
  expect([during,committed,await quotes(page)]).toEqual([[composed],[composed],[original]]);
}));

const png='iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNQcDgAAAGkASH3FkXwAAAAAElFTkSuQmCC';
test.each([false,true])('native photo paste with text=%s keeps the draft and its quote rows correct',text=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const input=editor(page), original='lead\n> Before | After', start=original.indexOf('|'), insert='paste\n> second';
  await input.fill(original);
  await input.evaluate(async(el,{png,text,insert,start})=>{
    const clip={'image/png':new Blob([Uint8Array.fromBase64(png)],{type:'image/png'})};
    if(text) clip['text/plain']=new Blob([insert],{type:'text/plain'});
    await navigator.clipboard.write([new ClipboardItem(clip)]);
    el.setSelectionRange(start,start+1);
    el.addEventListener('paste',e=>{el.dataset.paste=JSON.stringify([e.isTrusted,e.defaultPrevented]);},{once:true});
  },{png,text,insert,start});
  await input.press('Control+v');
  await dom(page,'#channel-form .picks:not([hidden]) canvas');
  const end=start+insert.length;
  expect(await draftState(input)).toEqual(text?['lead\n> Before paste\n> second After',end,end]:[original,start,start+1]);
  expect(JSON.parse(await input.getAttribute('data-paste'))).toEqual([true,!text]);
  expect(posts(server)).toEqual([]);expect(server.http.some(row=>row.url.startsWith('/upload'))).toBe(false);
  expect(await quotes(page)).toEqual(text?['> Before paste','> second After']:['> Before | After']);
},{permissions:['clipboard-read','clipboard-write']}));

test('quoted scoped drafts restore and only clear after a durable enqueue',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Quote a reply to this thread');
  server.fake.inject('demo','A plain prior reply',{thread:root.id});
  await page.addInitScript(()=>{
    window.quoteOnline=true;
    Object.defineProperty(navigator,'onLine',{get:()=>window.quoteOnline});
    const set=Storage.prototype.setItem;
    Storage.prototype.setItem=function(key,value) {
      if(key==='atm-chat-outbox-1'&&window.quoteDenyStore) throw new DOMException('Fixture quota','QuotaExceededError');
      return set.call(this,key,value);
    };
  });
  await openChannel(page,server);
  const main=editor(page), reply=editor(page,'thread'), thread=form(page,'thread');
  const check=thread.getByRole('checkbox'), send=thread.locator('button[type=submit]');
  const mainText='> Main draft', body='intro\n> Thread draft\n>> continued';
  await main.fill(mainText);await select(main,2,6);await openThread(page,root.id);
  await check.check();await reply.fill(body);await select(reply,8,14);
  await page.locator('#thread-back').click();await dom(page,'#app[data-pane=channel]');
  expect(await draftState(main)).toEqual([mainText,2,6]);const mainQuotes=await quotes(page);
  await openThread(page,root.id);
  expect(await draftState(reply)).toEqual([body,8,14]);expect(await check.isChecked()).toBe(true);
  const restored=await quotes(page,'thread');
  await page.evaluate(()=>{window.quoteOnline=false;window.quoteDenyStore=true;dispatchEvent(new Event('offline'));});
  await dom(page,'#app[data-phase=offline]');await send.click();
  expect(await reply.inputValue()).toBe(body);expect(await check.isChecked()).toBe(true);
  const refused=await quotes(page,'thread');
  await page.evaluate(()=>{window.quoteDenyStore=false;});await send.click();
  expect(await reply.inputValue()).toBe('');expect(await check.isChecked()).toBe(false);
  expect(await quotes(page,'thread')).toEqual([]);
  const [[channel,key,stored,threadId,share]]=await page.evaluate(()=>JSON.parse(localStorage.getItem('atm-chat-outbox-1')));
  expect([channel,stored,threadId,share]).toEqual(['demo',body,root.id,true]);expect(posts(server)).toEqual([]);
  await page.evaluate(()=>{window.quoteOnline=true;dispatchEvent(new Event('online'));});
  await dom(page,'#replies article[data-post-id] .body blockquote');
  expect(posts(server)).toEqual([{client_key:key,body,reply_to:root.id,also_in_chat:true}]);
  expect([mainQuotes,restored,refused]).toEqual([[mainText],['> Thread draft','>> continued'],['> Thread draft','>> continued']]);
}));

test('the explicit service-worker Reload restores the raw quote and selection',()=>withChat(browser,async(page,server)=>{
  const revision=mkdtempSync(join(tmpdir(),'atm-quote-shell-'));
  try {
    cpSync(resolve(process.env.ATM_CHAT_TEST_DIST??'dist'),revision,{recursive:true});
    appendFileSync(join(revision,'index.html'),'\n<!-- updated synthetic shell -->\n');
    execFileSync(process.execPath,['scripts/build-shell.mjs',revision]);
    await openChannel(page,server);
    await page.evaluate(async()=>{
      const sw=navigator.serviceWorker;await sw.ready;
      if(!sw.controller) await new Promise(done=>sw.addEventListener('controllerchange',done,{once:true}));
    });
    const input=editor(page), body='intro\n> Keep this draft';
    await input.fill(body);await select(input,8,12);
    server.publish(revision);
    await page.evaluate(async()=>(await navigator.serviceWorker.getRegistration()).update());
    await dom(page,'#update-banner:not([hidden])');
    const navigated=page.waitForEvent('framenavigated');
    await page.locator('#update-reload').click();await navigated;
    await dom(page,'#app[data-pane=channel][data-phase=live]');
    expect(await draftState(input)).toEqual([body,8,12]);
    expect(await quotes(page)).toEqual(['> Keep this draft']);
  } finally {rmSync(revision,{recursive:true,force:true});}
},{serviceWorkers:'allow'}));
