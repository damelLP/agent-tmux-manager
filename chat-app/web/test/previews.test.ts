import { expect, it, vi } from 'vitest';
import { createPreviews, previewLinks } from '../src/previews.ts';
import type { PostId } from '../src/wire.ts';

const json=(data:unknown)=>new Response(JSON.stringify(data),{headers:{'Content-Type':'application/json'}});
const post:PostId='m10', url='https://example.test/first', other='https://example.test/second';
const card=(url:string,title:string)=>({url,title,site:'Example',fetched_at:5});
const row={id:post,author:'owner',removed:false};

it('takes the first three distinct rendered hrefs, not links in code or image syntax',()=>{
  expect(previewLinks('`https://code.test/` ![literal](https://image.test/)\n'+
    '> **[Read](https://ONE.test#there)** and https://one.test/#here.\n\n```sh\nhttps://fence.test/\n```\n'+
    '1. [Next](https://two.test/q?k=v#part)\n2. (https://three.test/a).\n3. https://four.test/'))
    .toEqual(['https://one.test/','https://two.test/q?k=v','https://three.test/a']);
});

it.each([429,503,'network error'])('preserves a displayed card when an edit fails: %s',async outcome=>{
  const calls:string[]=[];
  const previews=createPreviews(async(_input,init)=>{
    calls.push(String(init?.method));
    if(init?.method==='GET') return json({posts:{m10:[card(url,'Shown')]}});
    if(typeof outcome==='string') throw new TypeError(outcome);
    return new Response(null,{status:outcome});
  },()=>{});
  await previews.read([row]);await previews.write(post,`Edited: ${url}`);
  expect(calls).toEqual(['GET','POST']);expect(previews.get(post)).toEqual([card(url,'Shown')]);
});

it('keeps cards cleared after a disabled response, including late reads and writes',async()=>{
  const reading=Promise.withResolvers<Response>(), writing=Promise.withResolvers<Response>();
  const calls:string[]=[], shown=card(url,'Shown');
  const previews=createPreviews(async(input,init)=>{
    calls.push(`${init?.method} ${input}`);
    if(calls.length===1) return json({posts:{m10:[shown],m11:[shown]}});
    if(init?.method==='GET') return reading.promise;
    if(JSON.parse(String(init?.body)).post==='m11') return writing.promise;
    return new Response(JSON.stringify({error:'disabled'}),{status:404});
  },()=>{});
  await previews.read([row,{id:'m11'}]);
  expect(previews.get(post)).toEqual([shown]);expect(previews.get('m11')).toEqual([shown]);
  const lateRead=previews.read([{id:'m12'}]), lateWrite=previews.write('m11',url);
  await previews.write(post,url);
  expect(previews.get(post)).toBeUndefined();expect(previews.get('m11')).toBeUndefined();
  reading.resolve(json({posts:{m12:[shown]}}));writing.resolve(json({cards:[shown]}));
  await Promise.all([lateRead,lateWrite]);
  await previews.read([row]);await previews.write(post,url);
  expect([post,'m11','m12'].map(id=>previews.get(id as PostId))).toEqual([undefined,undefined,undefined]);
  expect(calls).toEqual(['GET /preview?posts=m10,m11','GET /preview?posts=m12','POST /preview','POST /preview']);
});

it('ignores a read whose body finishes after previews are disabled',async()=>{
  const started=Promise.withResolvers<void>(), body=Promise.withResolvers<Uint8Array>();
  const previews=createPreviews(async(_input,init)=>init?.method==='GET'?
    new Response(new ReadableStream({async pull(controller){
      started.resolve();controller.enqueue(await body.promise);controller.close();
    }},{highWaterMark:0})):new Response(JSON.stringify({error:'disabled'}),{status:404}),()=>{});
  const reading=previews.read([row]);await started.promise;
  await previews.write('m11',url);
  body.resolve(new TextEncoder().encode(JSON.stringify({posts:{m10:[card(url,'Late')]}})));
  await reading;expect(previews.get(post)).toBeUndefined();
});

it('keeps a slow POST alive after the eight-second waiting window',async()=>{
  vi.useFakeTimers();
  const deadlines:number[]=[];
  const timeout=vi.spyOn(AbortSignal,'timeout').mockImplementation(ms=>{
    deadlines.push(ms);const c=new AbortController();setTimeout(()=>c.abort(),ms);return c.signal;
  });
  try {
    const held=Promise.withResolvers<Response>();let signal:AbortSignal|null|undefined;
    const previews=createPreviews(async(_input,init)=>{
      if(init?.method==='GET') return json({posts:{}});
      signal=init?.signal;return held.promise;
    },()=>{});
    await previews.read([row]);const writing=previews.write(post,url);
    await vi.advanceTimersByTimeAsync(8000);expect(previews.get(post)).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1500);expect(signal?.aborted).toBe(false);
    held.resolve(json({cards:[card(url,'Late')]}));await writing;
    expect(previews.get(post)).toEqual([card(url,'Late')]);expect(deadlines).toEqual([8000,12000]);
  } finally {timeout.mockRestore();vi.useRealTimers();}
});

it('skips an empty replacement when neither the old message nor the store has a list',async()=>{
  const calls:string[]=[];
  const previews=createPreviews(async(_input,init)=>{calls.push(String(init?.method));return json({posts:{}});},()=>{});
  await previews.read([row]);await previews.write(post,'','plain old message');
  expect(calls).toEqual(['GET']);
  // A confirmed previous link can have a bridge list even if GET returned no card.
  await previews.write(post,'',url);expect(calls).toEqual(['GET','POST']);
});

it('does not restore a deleted preview from a read that started before the delete',async()=>{
  const held=Promise.withResolvers<Response>(), calls:string[]=[];
  const previews=createPreviews(async(input,init)=>{
    calls.push(`${init?.method} ${input}`);
    if(init?.method==='DELETE') return new Response(null,{status:204});
    if(calls.length===2) return held.promise;
    return json({posts:{m10:[card(url,'First')]}});
  },()=>{});
  await previews.read([row]);
  expect(previews.get(post)).toEqual([card(url,'First')]);
  const read=previews.read([row]);
  await previews.remove(post,url);
  held.resolve(json({posts:{m10:[card(url,'First')]}}));await read;
  expect(calls).toEqual(['GET /preview?posts=m10','GET /preview?posts=m10','DELETE /preview?post=m10&u=https%3A%2F%2Fexample.test%2Ffirst']);
  expect(previews.get(post)).toBeUndefined();
});

it('serializes overlapping edits to the same post so the newest text wins',async()=>{
  const held=Promise.withResolvers<Response>(), requests:unknown[]=[];
  const previews=createPreviews(async(_input,init)=>{
    const body=JSON.parse(String(init?.body));requests.push(body);
    return requests.length===1?held.promise:json({cards:[card(other,'Newest')]});
  },()=>{});
  const first=previews.write(post,url), second=previews.write(post,other,url);
  expect(requests).toEqual([{post:'m10',urls:[url]}]);
  held.resolve(json({cards:[card(url,'Earlier')]}));await Promise.all([first,second]);
  expect(requests).toEqual([{post:'m10',urls:[url]},{post:'m10',urls:[other]}]);
  expect(previews.get(post)).toEqual([card(other,'Newest')]);
});
