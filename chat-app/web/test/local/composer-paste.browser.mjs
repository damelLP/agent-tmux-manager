import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, launch, openChannel, openThread, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

// A 1x1 RGB PNG; exercise the real decoder and JPEG preparation.
const png='iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNQcDgAAAGkASH3FkXwAAAAAElFTkSuQmCC';
const pasteFiles=(input,files)=>input.evaluate((el,{files,png})=>{
  const clipboardData=new DataTransfer();
  for(const {name,type='image/png',contents=Uint8Array.fromBase64(png),size} of files) {
    clipboardData.items.add(new File([size===undefined?contents:new Uint8Array(size)],name,{type}));
  }
  el.dispatchEvent(new ClipboardEvent('paste',{clipboardData,bubbles:true,cancelable:true}));
},{files,png});
const submit=form=>`${form} button[type=submit]`;
const ready=form=>`${submit(form)}:not([disabled])`;
const posts=server=>server.frames.filter(f=>f.method==='channel.post').map(f=>f.params);
const channelForm='#channel-form';

test.each([['channel','demo'],['thread','demo'],['DM','demo/lead+owner']])(
  'pasting an image into the %s composer stages it until Send', (kind,channel)=>withChat(browser,async(page,server)=>{
    const form=kind==='thread'?'#thread-form':channelForm, input=page.locator(`${form} textarea`);
    const draft='Keep this draft', path='/fixture/clipboard.jpg', uploads=[];
    await page.route('**/upload?*',route=>{
      const request=route.request();
      uploads.push({method:request.method(),type:request.headers()['content-type'],
        name:new URL(request.url()).searchParams.get('name')});
      return route.fulfill({status:201,json:{path,size:request.postDataBuffer()?.length??0}});
    });
    const root=kind==='thread'?server.fake.inject(channel,'Thread for a pasted image'):undefined;
    if(root) server.fake.inject(channel,'An existing reply',{thread:root.id});
    await openChannel(page,server,channel);
    if(root) await openThread(page,root.id);
    await input.fill(draft);
    await pasteFiles(input,[{name:'clipboard.png'}]);
    await dom(page,ready(form));
    expect(await page.locator(`${form} .picks canvas`).count()).toBe(1);
    await dom(page,`${form} .picks:not([hidden]) canvas[width]`);
    expect(await input.inputValue()).toBe(draft);
    expect(uploads).toEqual([]);
    expect(posts(server)).toEqual([]);
    await page.locator(submit(form)).click();
    await dom(page,`${form} .picks[hidden]`);
    expect(uploads).toEqual([{method:'POST',type:'image/jpeg',name:'clipboard.jpg'}]);
    expect(posts(server)).toEqual([expect.objectContaining({body:draft,attachments:[path],
      ...(root?{reply_to:root.id}:{channel})})]);
  }));

// Synthetic ClipboardEvents don't perform native text editing. Use Chromium's
// clipboard and keyboard for the selection and mixed-paste regressions.
test.each([
  ['image only',true,false,'Before | After'],
  ['text only',false,true,'Before clipboard After'],
  ['image and text',true,true,'Before clipboard After'],
])('native paste with %s preserves normal draft editing', (_label,image,text,want)=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const input=page.locator(`${channelForm} textarea`);
  await input.fill('Before | After');
  await input.evaluate(async(el,{image,text,png})=>{
    const types={};
    if(image) types['image/png']=new Blob([Uint8Array.fromBase64(png)],{type:'image/png'});
    if(text) types['text/plain']=new Blob(['clipboard'],{type:'text/plain'});
    await navigator.clipboard.write([new ClipboardItem(types)]);
    el.setSelectionRange(7,8);
    el.addEventListener('paste',e=>{
      el.dataset.paste=JSON.stringify([e.isTrusted,e.clipboardData.files.length,e.defaultPrevented]);
    },{once:true});
  },{image,text,png});
  await input.press('Control+v');
  await dom(page,`${channelForm} textarea[data-paste]`);
  expect(await input.inputValue()).toBe(want);
  expect(JSON.parse(await input.getAttribute('data-paste'))).toEqual([true,image?1:0,image&&!text]);
  if(!text) expect(await input.evaluate(el=>[el.selectionStart,el.selectionEnd])).toEqual([7,8]);
  await dom(page,ready(channelForm));
  expect(await page.locator(`${channelForm} .picks canvas`).count()).toBe(image?1:0);
  expect(posts(server)).toEqual([]);
},{permissions:['clipboard-read','clipboard-write']}));

test('pasted photos share the eight-file limit with the + picker',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const form=page.locator(channelForm), input=form.locator('textarea');
  await input.fill('Draft with a picked file');
  await form.getByRole('button',{name:'Attach',exact:true}).click();
  const chosen=page.waitForEvent('filechooser');
  await form.getByRole('button',{name:'Files',exact:true}).click();
  await (await chosen).setFiles({name:'picked.txt',mimeType:'text/plain',buffer:Buffer.from('picked file')});
  await dom(page,`${channelForm} .picks .file-chip`);
  await pasteFiles(input,Array.from({length:8},(_,i)=>({name:`image-${i}.png`})));
  await dom(page,ready(channelForm));
  expect(await form.locator('.picks button').evaluateAll(nodes=>nodes.map(b=>b.getAttribute('aria-label'))))
    .toEqual(['Remove picked.txt',...Array.from({length:7},(_,i)=>`Remove image-${i}.jpg`)]);
  expect(await form.getByRole('status').textContent()).toBe('8 files at most');
}));

test.each([
  [{name:'broken.png',contents:'not a PNG'},"Can't shrink this photo. Send it from Files to send it as is."],
  [{name:'oversized.txt',type:'text/plain',size:32*1024*1024+1},'This file is over 32 MiB.'],
])('a pasted %j reports the picker error and keeps the valid file', (bad,message)=>withChat(browser,async(page,server)=>{
  await openChannel(page,server);
  const form=page.locator(channelForm), input=form.locator('textarea');
  await input.fill('Draft with a copied file');
  await pasteFiles(input,[{name:'note.txt',type:'text/plain',contents:'A note'},bad]);
  await dom(page,ready(channelForm));
  expect(await form.locator('.picks .file-chip button').evaluateAll(nodes=>nodes.map(b=>b.getAttribute('aria-label'))))
    .toEqual(['Remove note.txt']);
  expect(await form.locator('.picks > *').count()).toBe(1);
  expect(await form.getByRole('status').textContent()).toBe(message);
  expect(posts(server)).toEqual([]);
}));
