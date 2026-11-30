import { recentConversations } from './sidebar.ts';
import { count, record } from './wire.ts';
import type { ChannelRow } from './wire.ts';
import type { Phase } from './state.ts';

export type UserSection = {id:string;name:string;channels:string[]};
export type SectionLayout = {revision:number;sections:UserSection[]};
export type SectionEdit = {type:'create';id:string;name:string;channel?:string}|{type:'rename';id:string;name:string}|
  {type:'bump';id:string;delta:-1|1}|{type:'remove';id:string}|{type:'reorder';id:string;before:string|null}|
  {type:'move';channel:string;to:string|null;at?:{channel:string;side:'before'|'after'}|null};
export const trimSection=(name:string)=>name.replace(/^\p{White_Space}+|\p{White_Space}+$/gu,'');
const conflict='Sections changed on another device. Review them and try again.';
const unknown='Could not confirm the save. Check the layout before trying again.';

function validSections(value:unknown):value is UserSection[] {
  const ids=new Set<string>(), names=new Set<string>(), filed=new Set<string>();
  const unique=(seen:Set<string>, key:string)=>!seen.has(key)&&!!seen.add(key);
  return Array.isArray(value)&&value.length<=16&&value.every(v=>{
    const {id,name,channels}=record(v)??{};
    return typeof id==='string'&&id.length===36&&/^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/.test(id)&&unique(ids,id)
      &&typeof name==='string'&&!!name&&trimSection(name)===name&&!/[\p{Cc}\p{Cs}\u2028\u2029]/u.test(name)
      &&new TextEncoder().encode(name).length<=64&&unique(names,name)&&Array.isArray(channels)&&channels.length<=128
      &&channels.every(c=>typeof c==='string'&&c.length>0&&c.length<=80&&!/[^a-z0-9/+-]/.test(c)&&unique(filed,c));
  })&&filed.size<=256;
}

export function projectSections(rows:ChannelRow[], layout?:SectionLayout) {
  const available=new Map(recentConversations(rows).map(row=>[row.id,row]));
  const custom=layout?.sections.map(({id,name,channels})=>({id,name,rows:channels.flatMap(key=>{
    const row=available.get(key);available.delete(key);return row??[];
  })}))??[];
  return {main:[...available.values()],custom};
}

export function editSections(base:SectionLayout, edit:SectionEdit):UserSection[]|undefined {
  const sections=base.sections.map(s=>({...s,channels:[...s.channels]}));
  const at=sections.findIndex(s=>s.id===(edit.type==='move'?edit.to:edit.id)), target=at<0?undefined:sections.at(at);
  if(edit.type==='move'||edit.type==='create') {
    const channel=edit.channel;
    if(edit.type==='move') {
      if(!target&&(edit.to!==null||edit.at!==undefined)) return;
      const source=sections.find(s=>s.channels.includes(edit.channel));
      if(source===target&&edit.at===undefined) return;
      const from=source?.channels.indexOf(edit.channel);
      if(edit.at&&(edit.at.channel===edit.channel||!target?.channels.includes(edit.at.channel))) return;
      if(source&&from!==undefined) source.channels.splice(from,1);
      if(target) {
        const to=edit.at?target.channels.indexOf(edit.at.channel)+Number(edit.at.side==='after'):target.channels.length;
        if(source===target&&from===to) return;
        target.channels.splice(to,0,edit.channel);
      }
    } else {
      if(target) return;
      if(channel) for(const s of sections) s.channels=s.channels.filter(c=>c!==channel);
      sections.push({id:edit.id,name:edit.name,channels:channel?[channel]:[]});
    }
  } else if(!target) return;
  else if(edit.type==='rename') {if(edit.name===target.name) return;target.name=edit.name;}
  else if(edit.type==='remove') sections.splice(at,1);
  else {
    sections.splice(at,1);
    const to=edit.type==='bump'?at+edit.delta:edit.before===null?sections.length:sections.findIndex(s=>s.id===edit.before);
    if(to<0||to>sections.length||to===at) return;
    sections.splice(to,0,target);
  }
  return validSections(sections)?sections:undefined;
}

export function createSections(fetcher:typeof fetch, changed:()=>void) {
  return createSetting(fetcher,changed,'Sections','sections',validSections,editSections,conflict,'Could not change sections. Check the layout and try again.');
}

type Layout<K extends string,V> = {revision:number} & Record<K,V>;
export function createSetting<K extends string,V,E>(fetcher:typeof fetch,changed:()=>void,name:string,key:K,valid:(v:unknown)=>v is V,
  update:(layout:Layout<K,V>,edit:E)=>V|undefined,conflict:string,invalid:string) {
  const path='/settings/'+name.toLowerCase(), unavailable=name+' unavailable.';
  const pack=(revision:number,value:V)=>({revision,[key]:value} as Layout<K,V>);
  let layout:Layout<K,V>|undefined, pending:AbortController|undefined, live=false, fresh=false, message='';
  const ready=()=>live&&fresh&&!pending;
  const snapshot=()=>({layout,ready:ready(),message:message||(!live&&layout?name+' read-only while disconnected.':'')});
  function link(phase:Phase, online:boolean) {
    const was=live;live=phase==='live'&&online;
    if(!live) {pending?.abort();pending=undefined;fresh=false;}
    if(phase==='identity'||phase==='origin') {layout=undefined;message='';}
    return live&&!was;
  }
  async function request(write?:Layout<K,V>):Promise<number|undefined> {
    if(!live||pending) return;
    const token=pending=new AbortController();changed();
    let lost=false;
    try {
      const response=await fetcher(path,{mode:'same-origin',cache:'no-store',redirect:'error',
        signal:AbortSignal.any([token.signal,AbortSignal.timeout(12_000)]),
        ...(write&&{method:'PUT',headers:{'Content-Type':'application/json'},body:JSON.stringify(write)})});
      if(pending!==token) return;
      const stale=!!write&&response.status===409;
      if(response.status===404||response.status===403) {
        layout=undefined;fresh=false;message=response.status===403?unavailable:'';return;
      }
      const data=(response.status===200||stale)&&record(await response.json());
      if(pending!==token) return;
      const value=data&&data[key];
      if(!data||!count(data.revision)||!valid(value)||write&&!stale&&data.revision!==write.revision+1) throw new Error();
      layout=pack(data.revision,value);fresh=true;
      if(stale||write||message!==unknown) message=stale?conflict:'';
      if(write&&!stale) return layout.revision;
    } catch {
      if(pending!==token) return;
      fresh=false;lost=!!write;message=lost?unknown:unavailable+' Refresh to try again.';
    } finally {
      if(pending===token) {pending=undefined;changed();if(lost) await request();}
    }
  }
  return {snapshot,link,refresh:()=>request(),dispose:()=>link('identity',false),async commit(revision:number,edit:E){
    if(!layout||!ready()) return;
    if(layout.revision!==revision) {message=conflict;changed();return;}
    const value=update(layout,edit);
    if(value) return request(pack(revision,value));
    message=invalid;changed();
  }};
}
export type Sections = ReturnType<typeof createSections>;
