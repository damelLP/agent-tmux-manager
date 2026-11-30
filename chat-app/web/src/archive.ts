import { createSetting } from './sections.ts';

function valid(ids:unknown):ids is string[] {
  return Array.isArray(ids)&&ids.length<=200&&ids.every(id=>typeof id==='string'&&id.length>0&&id.length<=131&&!/[^a-z0-9/+-]/.test(id))&&new Set(ids).size===ids.length;
}
export function createArchive(fetcher:typeof fetch,changed:()=>void) {
  return createSetting(fetcher,changed,'Archive','archived',valid,({archived},id:string)=>{
    const next=archived.includes(id)?archived.filter(key=>key!==id):[...archived,id];
    return valid(next)?next:undefined;
  },'Archive changed. Check Archived before trying again.','Cannot archive this conversation. Check Archived.');
}
