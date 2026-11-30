import { cp, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, frame, launch, openChannel, waitForPost, withChat } from './message-rig.mjs';

const path='/fixture/report.pdf', url='/file?p=%2Ffixture%2Freport.pdf', payload='fixture report bytes';
let browser, assets;
beforeAll(async()=>{
  assets=await mkdtemp(join(tmpdir(),'chat-chip-'));
  await cp(process.env.ATM_CHAT_TEST_DIST??'dist',assets,{recursive:true});
  // Chromium's download GET reaches the server without going through page.route.
  await writeFile(join(assets,'file'),payload);
  browser=await launch();
});
afterAll(async()=>{try{await browser?.close();}finally{if(assets) await rm(assets,{recursive:true});}});
test.each([
  [503,"Couldn't check this file.",true],
  ['network',"Couldn't check this file.",true],
  [403,'On the computer only',false],
  [404,'No longer there',false],
])('a HEAD %s leaves a download retry only for a transient failure', (outcome,detail,retry)=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject('demo','An attached report',{attachments:[path]});
  server.publish(assets);
  await page.route(server.origin+url,route=>route.request().method()!=='HEAD'?route.continue():
    outcome==='network'?route.abort():route.fulfill({status:outcome}));
  await openChannel(page,server);
  const row=await waitForPost(page,post.id);
  await row.locator('.file-chip small').evaluate((node,want)=>new Promise(resolve=>{
    const observer=new MutationObserver(check);
    function check(){if(node.textContent===want){observer.disconnect();resolve();}}
    observer.observe(node,{childList:true,characterData:true,subtree:true});check();
  }),detail);
  const link=row.getByRole('link',{name:/^report\.pdf/});
  expect(await link.count()).toBe(Number(retry));
  if(!retry) {
    expect(await row.getByRole('button',{name:/^report\.pdf/}).isDisabled()).toBe(true);
    return;
  }
  expect(await link.getAttribute('href')).toBe(url);
  const before=page.url();
  const [download]=await Promise.all([page.waitForEvent('download'),link.tap()]);
  expect(download.suggestedFilename()).toBe('report.pdf');
  expect(await readFile(await download.path(),'utf8')).toBe(payload);
  expect(page.url()).toBe(before);
},{hasTouch:true,acceptDownloads:true}));

function reportShown(page, phrase) {
  return page.evaluate(phrase=>new Promise(done=>{
    const viewer=document.querySelector('#photo-view');
    const observer=new MutationObserver(check);
    function check() {
      if(viewer.open&&[...viewer.children].some(n=>!n.hidden&&n.textContent.includes(phrase))) {
        observer.disconnect();done();
      }
    }
    observer.observe(viewer,{childList:true,characterData:true,attributes:true,subtree:true});check();
  }),phrase);
}

test('formats the Markdown attachment, leaves other text literal, and downloads HTML',()=>withChat(browser,async(page,server)=>{
  const markdown='/fixture/build notes.MD', log='/fixture/build.log', html='/fixture/report.html';
  const text='# Build notes\n\n- **3 checks passed**\n- `npm test`\n\n<b>Literal markup</b>\n\n'+
    '~~Obsolete step~~\n\n![Diagram](/diagram.png)\n\n[Reference](https://fixture.invalid/reference)\n';
  const document='<p>Saved HTML report</p>';
  const post=server.fake.inject('demo','Build files',{attachments:[markdown,log,html]});
  server.control.http=(req,res)=>{
    const url=new URL(req.url,server.origin), file=url.searchParams.get('p');
    if(url.pathname!=='/file'||![markdown,log,html].includes(file)) return false;
    const body=file===html?document:text;
    res.writeHead(200,{'Content-Type':file===html?'application/octet-stream':'text/plain; charset=utf-8',
      'Content-Length':Buffer.byteLength(body),'Cache-Control':'no-store'}).end(req.method==='HEAD'?undefined:body);
    return true;
  };
  await openChannel(page,server);
  const row=await waitForPost(page,post.id), viewer=page.getByRole('dialog');
  await row.getByRole('button',{name:/^build notes\.MD/}).click();
  await reportShown(page,'3 checks passed');
  expect(await viewer.locator('strong').allTextContents()).toEqual(['Build notes','3 checks passed']);
  expect(await viewer.locator('ul li').allTextContents()).toEqual(['3 checks passed','npm test']);
  expect(await viewer.locator('code').textContent()).toBe('npm test');
  expect(await viewer.locator('s').allTextContents()).toEqual(['Obsolete step']);
  expect(await viewer.textContent()).toContain('<b>Literal markup</b>');
  expect(await viewer.textContent()).toContain('![Diagram](/diagram.png)');
  expect(await viewer.locator('b, img:not([hidden]), iframe').count()).toBe(0);
  const link=viewer.getByRole('link',{name:'Reference'});
  expect(await link.getAttribute('href')).toBe('https://fixture.invalid/reference');
  expect(await link.getAttribute('rel')).toBe('noopener noreferrer');
  expect(server.http.some(req=>req.url==='/diagram.png')).toBe(false);

  await viewer.getByRole('button',{name:'Close'}).click();
  await row.getByRole('button',{name:/^build\.log/}).click();
  await reportShown(page,'3 checks passed');
  const plain=viewer.locator('pre:visible');
  expect(await plain.textContent()).toBe(text);
  expect(await plain.locator('*').count()).toBe(0);
  expect(await viewer.getByRole('link',{name:'Reference'}).count()).toBe(0);
  await viewer.getByRole('button',{name:'Close'}).click();
  await dom(page,`[data-post-id="${post.id}"] a[download="report.html"]`);
  const before=page.url();
  const [download]=await Promise.all([page.waitForEvent('download'),row.getByRole('link',{name:/^report\.html/}).click()]);
  expect(download.suggestedFilename()).toBe('report.html');
  expect(await readFile(await download.path(),'utf8')).toBe(document);
  expect(page.url()).toBe(before);
},{acceptDownloads:true}));

function serveAttachment(res,req,body,mime='text/plain; charset=utf-8') {
  res.writeHead(200,{'Content-Type':mime,'Content-Length':Buffer.byteLength(body),'Cache-Control':'no-store'})
    .end(req.method==='HEAD'?undefined:body);
}
const readyChip=(row,name)=>row.locator('button:not(:disabled)').filter({hasText:name});
async function filename(viewer,name) {
  const title=viewer.getByText(name,{exact:true});
  expect(await title.count()).toBe(1);
  expect(await title.isVisible()).toBe(true);
  return title;
}

test.each([[412,915,true],[1897,1080,false],[412,320,true]])('Markdown fits %i × %i and follows chat colors', (width,height,touch)=>
  withChat(browser, async(page,server)=>{
    const name='Release notes '+ 'long-'.repeat(30)+'.md', file='/fixture/'+name;
    const code='  npm run build\n  '+ '0123456789'.repeat(16), trace='segment_'.repeat(26);
    const text='# Release notes\n## Checks\n3. First check\n\n> Keep the quote\n\n```sh\n'+code+'\n```\n\n'+
      '| Check | Result |\n| --- | --- |\n| Preview | Pass |\n\nSee [Reference](https://fixture.invalid/doc).\n'+trace;
    const post=server.fake.inject('demo','Release artifacts',{attachments:[file]});
    server.control.http=(req,res)=>{
      const url=new URL(req.url,server.origin);
      if(url.pathname!=='/file'||url.searchParams.get('p')!==file) return false;
      serveAttachment(res,req,text);return true;
    };
    await openChannel(page,server);
    const row=await waitForPost(page,post.id);
    await readyChip(row,name).press('Enter');
    await reportShown(page,'Keep the quote');
    const viewer=page.getByRole('dialog',{name,exact:true}), close=viewer.getByRole('button',{name:'Close',exact:true});
    const target=await close.boundingBox();
    expect(target.height).toBeGreaterThanOrEqual(44);
    expect(target.width).toBeGreaterThanOrEqual(44);
    expect(await close.evaluate(b=>document.activeElement===b&&b.matches(':focus-visible'))).toBe(true);
    const title=await filename(viewer,name);
    expect(await title.evaluate(el=>el.scrollWidth>el.clientWidth)).toBe(true);
    const box=await viewer.boundingBox();
    expect(box.x).toBeGreaterThanOrEqual(12);
    expect(box.x+box.width).toBeLessThanOrEqual(width-12);
    expect(box.y).toBeGreaterThanOrEqual(12);
    expect(box.y+box.height).toBeLessThanOrEqual(height-12);
    expect(box.width).toBeLessThanOrEqual(736);
    const doc=viewer.locator('#file-markdown');
    expect(await doc.evaluate(el=>el.scrollWidth===el.clientWidth)).toBe(true);
    expect(await doc.textContent()).toContain(trace);
    expect(await doc.locator('ol').getAttribute('start')).toBe('3');
    expect(await doc.locator('blockquote').textContent()).toBe('Keep the quote');
    expect(await doc.getByRole('cell').allTextContents()).toEqual(['Preview','Pass']);
    expect(await doc.locator('pre').evaluate(el=>el.scrollWidth>el.clientWidth)).toBe(true);
    expect(await doc.locator('pre code').textContent()).toBe(code);
    expect(await doc.evaluate(el=>parseFloat(getComputedStyle(el.firstElementChild).fontSize)>parseFloat(getComputedStyle(el).fontSize))).toBe(true);
    if(height===320) {
      expect(await doc.evaluate(el=>{el.scrollTop=el.scrollHeight;return el.scrollTop;})).toBeGreaterThan(0);
      expect(await close.boundingBox()).toEqual(target);
    }
    const colors=()=>viewer.evaluate(el=>{
      const style=getComputedStyle, doc=el.querySelector('#file-markdown'), button=el.querySelector('button');
      return [style(el).backgroundColor,style(doc).color,style(doc.querySelector('pre')).backgroundColor,
        style(doc.querySelector('a')).color,style(button).outlineColor];
    });
    const dark=['rgb(29, 33, 49)','rgb(235, 231, 221)','rgb(38, 43, 63)','rgb(143, 179, 255)','rgb(240, 181, 74)'];
    expect(await colors()).toEqual(dark);
    await page.emulateMedia({colorScheme:'light'});
    expect(await colors()).toEqual(dark); // An OS preference alone is not an app theme.
    await page.evaluate(()=>{
      const s=document.documentElement.style;
      for(const [key,value] of Object.entries({pane:'#fffdfa',paper:'#242737',raise:'#eeece5',line:'#d0cdbf',link:'#234eac',amber:'#825100'})) s.setProperty('--'+key,value);
      s.colorScheme='light';
    });
    expect(await colors()).toEqual(['rgb(255, 253, 250)','rgb(36, 39, 55)','rgb(238, 236, 229)','rgb(35, 78, 172)','rgb(130, 81, 0)']);
  },{viewport:{width,height},hasTouch:touch,isMobile:touch,colorScheme:'dark'}));

test.each([[412,915],[1897,1080]])('a wide Markdown matrix stays inside the reader at %i px',(width,height)=>
  withChat(browser,async(page,server)=>{
    const name='Readiness matrix.md', file='/fixture/'+name;
    const text=await readFile(new URL('../fixtures/readiness-matrix.md',import.meta.url),'utf8');
    const post=server.fake.inject('demo','Release checklist',{attachments:[file]});
    server.control.http=(req,res)=>{
      const url=new URL(req.url,server.origin);
      if(url.pathname!=='/file'||url.searchParams.get('p')!==file) return false;
      serveAttachment(res,req,text);return true;
    };
    await openChannel(page,server);
    await readyChip(await waitForPost(page,post.id),name).click();
    await reportShown(page,'End of review.');await frame(page);
    const viewer=page.getByRole('dialog',{name}), table=viewer.getByRole('table');
    expect(await table.getByRole('columnheader').allTextContents()).toEqual(['Check','Evidence to review','Coverage','Follow-up']);
    const rows=table.getByRole('row');
    expect(await rows.count()).toBe(5);
    expect(await rows.nth(1).locator('strong').textContent()).toBe('Attachment preview');
    expect(await rows.nth(2).locator('code').innerText()).toBe('1  2');
    const aligned=await rows.nth(1).getByRole('cell').nth(2).evaluate(cell=>getComputedStyle(cell).textAlign);
    expect(aligned).toBe('right');
    const shots=process.env.ATM_CHAT_TEST_SHOTS;
    if(shots) await page.screenshot({path:join(shots,`matrix-${width}.png`)});
    const geometry=await table.evaluate(table=>{
      const wrapper=table.parentElement, doc=table.closest('#file-markdown');
      wrapper.scrollLeft=wrapper.scrollWidth;
      return {page:document.documentElement.scrollWidth,viewport:innerWidth,docOverflow:doc.scrollWidth-doc.clientWidth,
        wrapperScroll:wrapper.scrollLeft,overflow:getComputedStyle(wrapper).overflowX,
        lastRight:table.rows[0].cells[3].getBoundingClientRect().right,wrapperRight:wrapper.getBoundingClientRect().right};
    });
    expect(geometry.page).toBe(geometry.viewport);
    expect(geometry.docOverflow).toBe(0);
    if(width===412) {
      expect(geometry.overflow).toMatch(/auto|scroll/);
      expect(geometry.wrapperScroll).toBeGreaterThan(0);
    } else expect(geometry.wrapperScroll).toBe(0); // All four columns fit the desktop reader.
    expect(geometry.lastRight).toBeLessThanOrEqual(geometry.wrapperRight+1);
  },{viewport:{width,height},hasTouch:width===412,isMobile:width===412}));

test.each([[false,'Fenced example.md'],[true,'Example and results.md']])('Markdown keeps the fenced table example literal (with following results: %s)',(results,name)=>
  withChat(browser,async(page,server)=>{
    const file='/fixture/'+name, example='````\n| Label | Value |\n| --- | --- |\n| Eve | Wednesday |\n````';
    const source=results?example+'\n\n| Status | Count |\n| --- | ---: |\n| Ready | 4 |':example;
    const post=server.fake.inject('demo','Markdown examples',{attachments:[file]});
    server.control.http=(req,res)=>{
      const url=new URL(req.url,server.origin);
      if(url.pathname!=='/file'||url.searchParams.get('p')!==file) return false;
      serveAttachment(res,req,source);return true;
    };
    await openChannel(page,server);
    await readyChip(await waitForPost(page,post.id),name).click();
    await reportShown(page,results?'Ready':'Wednesday');
    const doc=page.getByRole('dialog',{name,exact:true}).locator('#file-markdown'), table=doc.getByRole('table');
    expect(await doc.locator('pre').count()).toBe(0);
    if(results) {
      expect(await doc.textContent()).toContain(example);
      expect(await table.count()).toBe(1);
      expect(await table.getByRole('columnheader').allTextContents()).toEqual(['Status','Count']);
      expect(await table.getByRole('cell').allTextContents()).toEqual(['Ready','4']);
    } else {
      expect(await doc.textContent()).toBe(example);
      expect(await table.count()).toBe(0);
    }
  },{viewport:{width:412,height:915},hasTouch:true,isMobile:true}));

test('a same-line backtick example in Markdown leaves following code and results intact',()=>withChat(browser,async(page,server)=>{
  const name='Commands.md', file='/fixture/'+name, example='````standalone example````';
  const source=example+'\n\n> The supported shell block follows\n```sh\necho ready\n```\n\n| Status | Count |\n| --- | ---: |\n| Ready | 4 |';
  const post=server.fake.inject('demo','Shell results',{attachments:[file]});
  server.control.http=(req,res)=>{
    const url=new URL(req.url,server.origin);
    if(url.pathname!=='/file'||url.searchParams.get('p')!==file) return false;
    serveAttachment(res,req,source);return true;
  };
  await openChannel(page,server);
  await readyChip(await waitForPost(page,post.id),name).click();
  await reportShown(page,'echo ready');
  const doc=page.getByRole('dialog',{name,exact:true}).locator('#file-markdown'), table=doc.getByRole('table');
  expect(await doc.locator(':scope > div').first().textContent()).toBe(example+'\n');
  expect(await doc.locator('blockquote').textContent()).toBe('The supported shell block follows');
  expect(await doc.locator('pre code').allTextContents()).toEqual(['echo ready']);
  expect(await table.count()).toBe(1);
  expect(await table.getByRole('columnheader').allTextContents()).toEqual(['Status','Count']);
  expect(await table.getByRole('cell').allTextContents()).toEqual(['Ready','4']);
},{viewport:{width:390,height:844},hasTouch:true,isMobile:true}));

test('Markdown keeps its title through loading and failure but does not leak into the next file',()=>withChat(browser,async(page,server)=>{
  const old='waiting.md', current='current.MD', missing='gone.md', log='literal.log', photo='tiny.gif';
  const body=new Map([[old,'Obsolete fixture'],[current,'Current fixture'],[missing,'Not delivered'],[log,'Plain fixture'],
    [photo,Buffer.from('R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7','base64')]]);
  const post=server.fake.inject('demo','Switch attachments',{attachments:[...body.keys()].map(n=>'/fixture/'+n)});
  const held=Promise.withResolvers();
  server.control.http=(req,res)=>{
    const url=new URL(req.url,server.origin), name=url.searchParams.get('p')?.replace(/^\/fixture\//,'');
    if(url.pathname!=='/file'||!body.has(name)) return false;
    if(req.method==='GET'&&name===old) held.resolve(()=>{
      if(!res.destroyed&&!res.writableEnded) serveAttachment(res,req,body.get(old));
    });
    else if(req.method==='GET'&&name===missing) res.writeHead(404).end();
    else serveAttachment(res,req,body.get(name),name===photo?'image/gif':undefined);
    return true;
  };
  await openChannel(page,server);
  const row=await waitForPost(page,post.id), viewer=page.getByRole('dialog'), close=viewer.getByRole('button',{name:'Close'});
  const open=name=>readyChip(row,name).press('Enter'), origin=page.url();
  const panel=()=>viewer.evaluate(el=>getComputedStyle(el).backgroundColor);
  await open(old);
  const release=await held.promise;
  try {
    await reportShown(page,'Opening…');
    await filename(viewer,old);
    const markdownPanel=await panel();
    const aborted=page.waitForEvent('requestfailed',req=>req.url().endsWith('waiting.md'));
    await page.keyboard.press('Escape');await aborted;
    expect(await readyChip(row,old).evaluate(el=>el===document.activeElement)).toBe(true);
    await open(current);await reportShown(page,'Current fixture');
    await filename(viewer,current);
    release();await frame(page);
    expect(await viewer.locator('#file-markdown').textContent()).toBe('Current fixture');
    expect(await viewer.getByText('Obsolete fixture').count()).toBe(0);
    await close.click();
    await open(missing);await reportShown(page,"Couldn't preview this file.");
    await filename(viewer,missing);
    expect(await panel()).toBe(markdownPanel);
    expect(await viewer.getByRole('link',{name:'Download'}).getAttribute('download')).toBe(missing);
    await close.click();
    await open(log);await reportShown(page,'Plain fixture');
    expect(await viewer.getByText(log,{exact:true}).count()).toBe(0);
    expect(await viewer.locator('pre:visible').textContent()).toBe('Plain fixture');
    expect(await panel()).not.toBe(markdownPanel);
    await close.click();
    await row.getByRole('button',{name:photo,exact:true}).click();
    await viewer.getByRole('img',{name:photo}).waitFor({state:'visible'});
    expect(await viewer.getByText(photo,{exact:true}).count()).toBe(0);
    expect(await panel()).not.toBe(markdownPanel);
    await viewer.getByRole('button',{name:'Back to conversation'}).click();
    expect(page.url()).toBe(origin);
  } finally {release();}
}));
