import { count, record } from './wire.ts';

type Preview = {label:string;tone:'done'|'active'|'neutral';percent?:number};
export type DashboardEntry = {id:string;title:string;by:string;updated_at:number;preview?:Preview[]};
const encoder=new TextEncoder();
const text=(v:unknown,bytes:number)=>typeof v==='string'&&v.length>0&&encoder.encode(v).length<=bytes;
function preview(v:unknown) {
  const p=record(v);
  return p&&text(p.label,48)&&(p.tone==='done'||p.tone==='active'||p.tone==='neutral')&&
    (p.percent===undefined||count(p.percent)&&p.percent<=100);
}
export function decodeDashboardList(value:unknown):DashboardEntry[]|undefined {
  const rows=record(value)?.pages, ids=new Set<string>();
  if(!Array.isArray(rows)||rows.length>20) return;
  for(const value of rows) {
    const p=record(value), id=p?.id;
    if(!p||typeof id!=='string'||!/^[a-z0-9][a-z0-9-]{0,47}$/.test(id)||ids.has(id)||
      !text(p.title,96)||!text(p.by,96)||!count(p.updated_at)||p.updated_at>253402300799999||
      p.preview!==undefined&&(!Array.isArray(p.preview)||p.preview.length>4||!p.preview.every(preview))) return;
    ids.add(id);
  }
  return rows as DashboardEntry[];
}

export async function readDashboard(channel:string,signal:AbortSignal):Promise<DashboardEntry[]|undefined> {
  const res=await fetch(`/dashboard/catalog?channel=${encodeURIComponent(channel)}`,{
    cache:'no-store',mode:'same-origin',redirect:'error',signal:AbortSignal.any([signal,AbortSignal.timeout(15_000)]),
  });
  if(!res.ok||!res.body) {void res.body?.cancel().catch(()=>{});return res.status===404?[]:undefined;}
  let left=65536;
  const bounded=res.body.pipeThrough(new TransformStream<Uint8Array,Uint8Array>({transform(chunk,controller){
    left-=chunk.length;if(left<0) controller.error();else controller.enqueue(chunk);
  }}));
  return decodeDashboardList(await new Response(bounded).json());
}
