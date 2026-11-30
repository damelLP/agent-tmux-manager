import { actionSheet, choice, tiles } from './action-sheet.ts';
import { editSections, trimSection } from './sections.ts';
import type { projectSections, SectionEdit, Sections } from './sections.ts';

type Custom=ReturnType<typeof projectSections>['custom'];
type Target={id?:string;channel?:string;trigger?:HTMLElement};
type ElementMaker=<K extends keyof HTMLElementTagNameMap>(tag:K,cls?:string,copy?:string)=>HTMLElementTagNameMap[K];
type ButtonMaker=(name:string,act:(b:HTMLButtonElement)=>void,cls?:string)=>HTMLButtonElement;
export function sectionMenu(app:HTMLElement,sections:Sections,el:ElementMaker,button:ButtonMaker,
  focus:(target:Target)=>void, eligible:(channel:string)=>boolean, onClose:()=>void) {
  const dialog=app.querySelector<HTMLDialogElement>('#section-editor')!, panel=dialog.querySelector('div')!;
  let opener:Target|undefined, generation=0;
  const actions=actionSheet(dialog,panel,()=>close());
  function close(restore=true) {
    actions.clear();const target=opener;generation++;opener=undefined;dialog.close();panel.replaceChildren();
    if(restore&&target) focus(target);
  }
  dialog.oncancel=e=>{e.preventDefault();close();};dialog.onclose=onClose;
  function draw(title:string,...controls:HTMLElement[]) {
    actions.clear();dialog.ariaLabel=title;panel.replaceChildren(el('h2','',title),...controls,button('Cancel',()=>close()));
    if(!dialog.open) dialog.showModal();
    panel.querySelector<HTMLElement>('input,button:not(:disabled)')?.focus();
  }
  function moves(custom:Custom,anchor?:HTMLElement) {
    const {ready,layout}=sections.snapshot(),channel=anchor?.dataset.channel??'';
    if(!ready||!layout||anchor?.dataset.sectionRow==='archive-only') return null;
    const option=(label:string,to:string|null)=>({label,to,disabled:!editSections(layout,{type:'move',channel,to})});
    return {revision:layout.revision,destinations:channel?[option('No section',null),...custom.map(s=>option(`${s.name} · ${s.rows.length}`,s.id))]:[]};
  }
  function open(target:Target, custom:Custom, anchor?:HTMLElement,archive?:()=>void,options=moves(custom,anchor)) {
    const {layout}=sections.snapshot();
    if(!options&&!archive||app.querySelector('dialog[open]')) return false;
    opener=target;
    async function save(edit:SectionEdit) {
      if(!dialog.open||target.channel&&!eligible(target.channel)) {close();return;}
      close(false);const token=generation;
      await sections.commit(layout!.revision,edit);
      if(token===generation&&!app.querySelector('dialog[open]')) focus(target);
    }
    function name(title:string, initial='', id?:string) {
      const form=el('form'), input=el('input');input.ariaLabel='Section name';input.required=true;input.value=initial;
      const submit=el('button','','Save');submit.type='submit';form.append(input,submit);
      input.oninput=()=>input.setCustomValidity('');
      form.onsubmit=e=>{
        e.preventDefault();const name=trimSection(input.value);
        const edit:SectionEdit=id?{type:'rename',id,name}:{type:'create',id:crypto.randomUUID(),name,channel:target.channel};
        if(name===initial&&id) {close();return;}
        if(!editSections(layout!,edit)) {input.setCustomValidity('Use a unique section name of 1 to 64 bytes.');input.reportValidity();return;}
        void save(edit);
      };draw(title,form);
    }
    const create=()=>name('New section');
    if(target.channel) {
      const channel=target.channel;
      const destinations=options?.destinations.map(({label,to,disabled})=>{
        const b=button(label,()=>{void save({type:'move',channel,to});});b.disabled=disabled;return b;
      })??[];
      const add=button('New section…',create);add.disabled=custom.length>=16;
      if(!anchor) return false;
      const primary=archive?[choice(button('Archive',()=>{close(false);if(eligible(channel)) archive();}),'archive')]:[];
      if(options) primary.push(choice(add,'add'));
      const first=archive?primary.at(0):destinations.find(b=>!b.disabled)??add;
      if(first) first.autofocus=true;
      dialog.ariaLabel=archive?'Conversation actions':'Move to section';actions.show(anchor,el('h2','',dialog.ariaLabel),tiles(...primary),...destinations.map(b=>choice(b,'folder')));
    } else if(target.id) {
      const id=target.id, at=custom.findIndex(s=>s.id===id), section=custom.at(at);
      if(at<0||!section) return false;
      const bump=(copy:string,delta:-1|1)=>{
        const b=button(copy,()=>{void save({type:'bump',id,delta});});b.disabled=at+delta<0||at+delta>=custom.length;return b;
      };
      draw(`${section.name} section options`,button('Rename section',()=>name('Rename section',section.name,id)),
        bump('Move up',-1),bump('Move down',1),button('Delete section',()=>draw('Delete section',
          el('p','','Its conversations go back to your main list.'),button('Delete',()=>{void save({type:'remove',id});}))));
    } else create();
    return true;
  }
  return {open,close,moves,checkAnchor:actions.checkAnchor,get shown(){return dialog.open;}};
}
