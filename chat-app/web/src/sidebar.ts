import { agentId, dmId, ownerPeer } from './wire.ts';
import type { AgentRow, ChannelRow } from './wire.ts';

export const recentConversations=(rows:ChannelRow[])=>rows.filter(c=>c.members.some(m=>m.address==='owner')&&(c.kind==='project'||c.last_post))
  .sort((a,b)=>b.activity_seq-a.activity_seq||a.id.localeCompare(b.id));
const projectOf=(id:string)=>id.split('/').at(0)??id;
export function backstageProject(c:ChannelRow) {
  const [a,b]=c.members.map(m=>m.address);
  if(!c.writable&&c.kind==='direct'&&c.members.length===2&&agentId(a)&&agentId(b)) return projectOf(a<b?a:b);
}
export const seatName=(id:string)=>(id.split('/').at(-1)??id).replace(/-/g,' ').replace(/^./,c=>c.toUpperCase());
export const seatRole=(c:ChannelRow)=>c.section==='chief'?'Chief':c.section==='lead'?'Lead':'';
const normalize=(s:string)=>s.trim().toLowerCase().replace(/[-\s]+/g,'-');
type Result = {project:string;address:string;name:string;state?:string;action:string;channel:string;recipient?:string};
export function pickerResults(channels:ChannelRow[],agents:AgentRow[],query:string,archived:readonly string[]=[]):Result[] {
  const q=normalize(query), people=new Map(agents.map(a=>[a.agent_id,a.state])), results:Result[]=[];
  for(const c of q?channels:recentConversations(channels)) {
    const hidden=archived.includes(c.id);if(hidden&&!q) continue;
    const peer=ownerPeer(c), role=seatRole(c), behind=backstageProject(c), room=c.kind==='project';
    const address=peer??(behind?c.members.map(m=>m.address).join(' + '):c.id);
    const name=peer?seatName(peer)+(role&&seatName(peer)!==role?` · ${role}`:''):room?`#${c.id}`:
      behind?c.members.map(m=>seatName(m.address)).join(' and '):c.section==='system'?'System':c.id;
    results.push({channel:c.id,address,name,project:behind??projectOf(address),state:peer?people.get(peer)??'Unknown':undefined,
      action:(hidden?'Archived · ':'')+(!c.writable?'Read only':room?'Open room':'Open DM')});
    if(peer) people.delete(peer);
  }
  if(!q) return results;
  for(const [recipient,state] of people) if(agentId(recipient)) results.push({channel:dmId(recipient),recipient,state,
    address:recipient,project:projectOf(recipient),name:seatName(recipient),action:'Message person'});
  return results.flatMap(r=>{
    const terms=[r.address,r.channel,r.name,r.project,r.address.split('/').at(-1)??''].map(normalize);
    const rank=terms.includes(q)?0:terms.some(t=>t.startsWith(q))?1:terms.some(t=>t.includes(q))?2:3;
    return rank===3?[]:[{r,rank}];
  }).sort((a,b)=>a.rank-b.rank||a.r.address.localeCompare(b.r.address)).map(x=>x.r);
}
