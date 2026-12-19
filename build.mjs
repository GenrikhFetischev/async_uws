import {readFileSync as read, writeFileSync as write, copyFileSync as copy} from 'node:fs';
import {marked} from 'marked';
import hljs from 'highlight.js';
const get = p => read(p,'utf8');
const github = 'https://github.com/GenrikhFetischev/';
const pages = [
 ['index','Overview','Start here','uWebSockets for Rust','Build HTTP and WebSocket servers in Rust with Tokio, event-loop callbacks or raw C bindings.'],
 ['quickstart','Quickstart','Start here','Your first HTTP server','Run a local Rust server, send a request and shut it down cleanly with async_uws.'],
 ['http','HTTP & shared state','Async tutorials','HTTP and shared state','Count visits across requests and echo a POST body with async_uws.'],
 ['websocket','WebSocket echo','Async tutorials','WebSocket echo','Serve HTTP and WebSockets on one listener, then test a full message round trip.'],
 ['sync','Sync callbacks','Under the hood','The synchronous API','Use uwebsockets_rs to handle requests directly on the native loop.'],
 ['native','Native builds & FFI','Under the hood','Native builds and FFI','Understand libuwebsockets-sys, choose Cargo features and install an ABI 2 library.'],
 ['migration','Upgrade to 0.2.0','Maintenance','Upgrade from 0.1 to 0.2','Move the three crates together, check native compatibility and diagnose common build failures.']
];
const crates = [
 ['async_uws','Tokio','Use async handlers, shared state and typed WebSocket messages.','quickstart'],
 ['uwebsockets_rs','Callbacks','Handle requests directly on the event loop with scoped borrows.','sync'],
 ['libuwebsockets-sys','FFI','Build the C bridge, link native libraries and access raw bindings.','native']
];
const paths = {
 index:'M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z',
 quickstart:'M5 3l15 9-15 9z',
 http:'M4 7h16l-4-4M20 17H4l4 4',
 websocket:'M13 2L4 14h7l-1 8 10-13h-8z',
 sync:'M4 12a8 8 0 1 1 3 6 M4 5v7h6',
 native:'M5 5h14v14H5z M9 9h6v6H9z M9 2v3m6-3v3M9 19v3m6-3v3M2 9h3m-3 6h3m14-6h3m-3 6h3',
 migration:'M12 20V4m-7 7 7-7 7 7',
 out:'M6 18 18 6M6 6h12v12', arrow:'M3 12h17m-7-7 7 7-7 7',
 search:'M18 10a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0ZM16 16l5 5',
 menu:'M3 6h18M3 12h18M3 18h18',
 copy:'M9 9h11v12H9z M15 6V3H4v12h2',
 moon:'M21 13A9 9 0 0 1 11 3a9 9 0 1 0 10 10Z',
};
const icon = k=>`<svg aria-hidden="true" viewBox="0 0 24 24"><path d="${paths[k]}"/></svg>`;
const escape=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;');
const refs=n=>`<div class="refs"><a href="https://docs.rs/${n}/0.2.0/">API reference ${icon('out')}</a><a href="https://crates.io/crates/${n}/0.2.0">crates.io ${icon('out')}</a><a href="${github+n}">Repository ${icon('out')}</a></div>`;
const cards='<div class="cards">'+crates.map(([n,type,desc,id],i)=>`<a href="${id}.html"><span class="type"><b>0${i+1}</b> ${type} ${icon('arrow')}</span><strong>${n}</strong><span>${desc}</span></a>`).join('')+'</div>';
const slug=t=>t.toLowerCase().replace(/[^a-z0-9]+/g,'-').replace(/-$/,'');
const search=[];
for(const [i,[id,label,group,title,desc]] of pages.entries()){
 const toc=[];
 const renderer=new marked.Renderer();
 renderer.heading=({depth,text})=>{
   const anchor=slug(text);
   if(depth===2)toc.push([anchor,text]);
   return `<h${depth} id="${anchor}"><a href="#${anchor}">${text}</a></h${depth}>`;
 };
 renderer.code=({lang,text})=>{
   const [language,file]=lang.split(' ');
   const body=hljs.highlight(text,{language}).value;
   return `<div class="sample"><div><span>${file||({bash:'Terminal',toml:'Cargo.toml',c:'C'}[language]||language)}</span><button class="copy">${icon('copy')}<span>Copy</span></button></div><pre tabindex="0"><code>${body}</code></pre></div>`;
 };
 const md=get('src/'+id+'.md').replace(/^@include (.+)$/gm,(_,f)=>'~~~'+(f.endsWith('.rs')?'rust src/main.rs':'toml Cargo.toml')+'\n'+get('examples/'+f)+'~~~');
 const article=marked.parse(md,{renderer}).replace('<p>@cards</p>',cards).replace(/<p>@ref (.+?)<\/p>/g,(_,n)=>refs(n));
 search.push({title,url:id+'.html',text:desc});
 for(const section of md.split(/^## /m).slice(1)){
   const [heading,...rest]=section.split('\n');
   search.push({title:heading,url:id+'.html#'+slug(heading),text:rest.join(' '),page:label});
 }
 const nav=pages.map(([key,l,g],j)=>(pages[j-1]?.[2]!==g?'<h3>'+g+'</h3>':'')+`<a ${id===key?'aria-current="page"':''} href="${key}.html">${icon(key)}${l}</a>`).join('');
 const pager=[i-1,i+1].map(j=>pages[j]?`<a href="${pages[j][0]}.html"><small>${j<i?'Previous':'Next'}</small>${pages[j][1]} ${icon('arrow')}</a>`:'<span></span>').join('');
 const home=id==='index';
 write('docs/'+id+'.html',`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${title} · uWS Rust</title><meta name="description" content="${escape(desc)}">
<link rel="icon" href="mark.svg"><link rel="stylesheet" href="style.css">
<script>try{document.documentElement.dataset.theme=localStorage.uwsTheme||'light'}catch{}</script>
<script defer src="search.js"></script><script defer src="app.js"></script></head>
<body><a class="skip" href="#content">Skip to content</a>
<header><div class="top">
<button id="menu" aria-label="Toggle navigation" aria-expanded="false" aria-controls="side">${icon('menu')}</button>
<a class="brand" href="index.html"><img width="34" height="34" src="mark.svg" alt="">uWS <span>Rust</span></a><span class="version">v0.2.0</span>
<button id="search" aria-label="Search documentation">${icon('search')}<span>Search documentation</span><kbd>/</kbd></button>
<button id="theme" aria-label="Switch color theme">${icon('moon')}</button>
<a class="repo" href="${github}async_uws/tree/gh-pages">GitHub ${icon('out')}</a>
</div></header>
<div class="layout ${home?'home':''}">
<nav id="side" aria-label="Guide">${nav}<h3>API reference</h3>${crates.map(([n])=>`<a class="api" href="https://docs.rs/${n}/0.2.0/">${n}${icon('out')}</a>`).join('')}</nav>
<main id="content">
${home?`<div class="hero"><div><div class="overline">Rust developer guide</div><h1>uWebSockets<br>for <em>Rust</em></h1><p>${desc}</p><a class="cta" href="quickstart.html">Start building ${icon('arrow')}</a></div><img src="stack.svg" alt="The three layers, from async handlers down to the native C bridge"></div>`:`<div class="intro"><div class="overline">${group}</div><h1>${title}</h1><p>${desc}</p></div>`}
<article>${article}</article><div class="pager">${pager}</div>
<footer><span>uWS Rust · 0.2.0</span><a href="${github}async_uws/blob/gh-pages/src/${id}.md">Page source ${icon('out')}</a></footer>
</main>
${home?'':'<aside><h3>On this page</h3>'+toc.map(([a,t])=>'<a href="#'+a+'">'+t+'</a>').join('')+'</aside>'}
</div><dialog aria-label="Search the guide"><form method="dialog">${icon('search')}<input type="search" placeholder="Search pages and examples" aria-label="Search pages and examples"><button>Esc</button></form><div id="results"></div></dialog></body></html>`);
}
write('docs/search.js','window.guide='+JSON.stringify(search)+';');
for(const f of ['style.css','app.js','mark.svg','stack.svg'])copy('src/'+f,'docs/'+f);
write('docs/.nojekyll','');
