import { parseMessage } from './markup.ts';
import type { Markup } from './markup.ts';
import { record } from './wire.ts';
import type { PostId, PostRow } from './wire.ts';

type Card = {url:string;site:string;title:string;description?:string};
export const pageUrl=(href:string)=>href.replace(/#.*/,'');
export function previewLinks(body:string):string[] {
  const hrefs=new Set<string>();
  function visit(tokens:Markup[]) {
    for(const token of tokens) {
      if(hrefs.size===3) break;
      if(typeof token==='string') continue;
      if(token.tag==='a') hrefs.add(pageUrl(token.href));
      if('children' in token) visit(token.children);
    }
  }
  visit(parseMessage(body));return [...hrefs];
}
function decode(value:unknown):Card[] {
  return Array.isArray(value)?value.slice(0,3).filter(c=>c&&typeof c.url==='string'&&typeof c.title==='string'&&
    typeof c.site==='string'&&(c.description===undefined||typeof c.description==='string')):[];
}

export function createPreviews(fetcher:typeof fetch,changed:()=>void) {
  const data=new Map<PostId,Card[]>(), reads=new Map<PostId,object>(), writes=new Map<PostId,Promise<Card[]|undefined>>();
  let enabled:boolean|undefined, generation=0;
  const show=(id:PostId,cards?:Card[])=>cards?.length?!!data.set(id,cards):data.delete(id);
  async function request(query:string,method='GET',value?:{post:PostId;urls:string[]}) {
    if(enabled===false) return;
    try {
      const response=await fetcher('/preview'+query,{method,mode:'same-origin',cache:'no-store',redirect:'error',signal:AbortSignal.timeout(method==='POST'?12000:8000),
        ...(value&&{headers:{'Content-Type':'application/json'},body:JSON.stringify(value)})});
      if(response.status===404) {enabled=false;reads.clear();if(data.size){data.clear();changed();}}
      if(response.ok&&enabled!==false) {enabled=true;return response.status===204?{}:record(await response.json());}
    } catch { /* A preview is optional, even while offline. */ }
  }
  async function read(rows:readonly Pick<PostRow,'id'>[]) {
    if(enabled===false) return;
    const ids=rows.filter(r=>!writes.has(r.id)).slice(0,50).map(r=>r.id), stamp={};
    if(!ids.length&&enabled!==undefined) return;
    for(const id of ids) reads.set(id,stamp);
    const posts=record((await request(`?posts=${ids.join(',')}`))?.posts);
    let dirty=false;
    for(const id of ids) if(reads.get(id)===stamp) {
      reads.delete(id);
      if(posts) dirty=show(id,decode(posts[id]))||dirty;
    }
    if(dirty) changed();
  }
  async function mutate(post:PostId,work:(cards?:Card[])=>Promise<Card[]|undefined>) {
    // A read sampled before a local write must not undo it. Serialize writes to the same post.
    const prior=writes.get(post), at=generation;
    const next=prior?prior.then(cards=>at===generation?work(cards):undefined):work(data.get(post));
    writes.set(post,next);reads.delete(post);
    const cards=await next;
    if(writes.get(post)!==next) return;
    writes.delete(post);
    if(enabled!==false&&show(post,cards)) changed();
  }
  return {
    get:(post:PostId)=>data.get(post),read,
    async write(post:PostId,body:string,previous='') {
      if(enabled===false) return;
      const urls=previewLinks(body);
      if(urls.length||data.has(post)||writes.has(post)||previous&&previewLinks(previous).length) await mutate(post,async cards=>{
        const result=await request('','POST',{post,urls});return result?decode(result.cards):cards;
      });
    },
    remove:(post:PostId,url:string)=>mutate(post,async cards=>(await request(`?post=${post}&u=${encodeURIComponent(url)}`,'DELETE'))?
      cards?.filter(c=>c.url!==url):cards),
    clear() {generation++;data.clear();reads.clear();writes.clear();},
  };
}
export type Previews = ReturnType<typeof createPreviews>;
