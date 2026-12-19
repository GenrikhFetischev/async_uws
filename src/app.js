const $ = s=>document.querySelector(s);
const menu=$('#menu'), dialog=$('dialog'), input=$('input'), list=$('#results');
function toggle(open){
  document.body.classList.toggle('open',open);
  menu.setAttribute('aria-expanded',open);
}
menu.onclick=()=>toggle(!document.body.classList.contains('open'));
$('main').onclick=()=>toggle(false);
$('#theme').onclick=()=>{
  const el=document.documentElement;
  el.dataset.theme=el.dataset.theme==='dark'?'light':'dark';
  try{localStorage.uwsTheme=el.dataset.theme}catch{}
};
for(const btn of document.querySelectorAll('.copy')){
  btn.onclick=async()=>{
    const code=btn.closest('.sample').querySelector('code');
    try{
      await navigator.clipboard.writeText(code.textContent);
      btn.lastElementChild.textContent='Copied';
    }catch{
      const range=document.createRange();range.selectNodeContents(code);
      const selection=getSelection();selection.removeAllRanges();selection.addRange(range);
      btn.lastElementChild.textContent='Selected';
    }
    setTimeout(()=>btn.lastElementChild.textContent='Copy',1800);
  };
}
function results(){
  const q=input.value.trim().toLowerCase();
  const matches=window.guide.filter(x=>q?q.split(/\s+/).every(t=>(x.title+' '+x.text+' '+(x.page||'')).toLowerCase().includes(t)):!x.page);
  if(q){
    const rank=x=>x.title.toLowerCase()===q?3:x.title.toLowerCase().includes(q)?2:x.title.toLowerCase().includes(q.split(' ')[0])?1:0;
    matches.sort((a,b)=>rank(b)-rank(a));
  }
  list.replaceChildren();
  if(!matches.length) list.textContent='No matches. Try “TLS”, “echo” or “callbacks”.';
  for(const entry of matches){
    const link=document.createElement('a');
    link.href=entry.url;link.textContent=entry.title;
    const context=document.createElement('small');context.textContent=entry.page||'Guide';
    link.append(context);link.onclick=()=>dialog.close();list.append(link);
  }
  list.scrollTop=0;
}
input.oninput=results;
$('#search').onclick=()=>{toggle(false);dialog.showModal();input.value='';results();input.focus()};
document.addEventListener('keydown',e=>{
  if(e.key==='Escape')toggle(false);
  if(!dialog.open && (e.key==='/'||((e.metaKey||e.ctrlKey)&&e.key==='k'))){
    e.preventDefault();$('#search').click();
  } else if(dialog.open && e.target===input && e.key==='Enter'){
    e.preventDefault();list.querySelector('a')?.click();
  } else if(dialog.open && ['ArrowDown','ArrowUp'].includes(e.key)){
    e.preventDefault();
    const links=[input,...list.querySelectorAll('a')];
    links[Math.max(0,Math.min(links.length-1,links.indexOf(e.target)+(e.key==='ArrowDown'?1:-1)))].focus();
  }
});
dialog.onclick=e=>{if(e.target===dialog)dialog.close()};
const sections=[...document.querySelectorAll('article h2')];
function highlight(){
 const current=sections.filter(h=>h.getBoundingClientRect().top<=128).pop()||sections[0];
 for(const link of document.querySelectorAll('aside a'))link.classList.toggle('active',link.hash==='#'+current.id);
}
highlight();addEventListener('scroll',highlight,{passive:true});
