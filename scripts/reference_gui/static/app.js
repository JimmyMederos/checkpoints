"use strict";
const $ = id => document.getElementById(id);
const token = location.pathname.split("/")[2];
const base = location.pathname;
const state = {project:"",store:"",selected:null,checkpoint:null,jobs:[],busy:false,connected:false};
const labels = {initialize:"Initialize store",workspaces:"Read working trees",status:"Check current files",adopt:"Add working tree",save_project:"Save project checkpoint",save_workspace:"Save tree checkpoint",history:"Read checkpoint history",recover:"Recover files"};
function node(tag, cls, text) { const e=document.createElement(tag); if(cls)e.className=cls; if(text!==undefined)e.textContent=text; return e; }
function notice(message, kind="") { $("notice").className="notice "+kind; $("notice").textContent=message; }
function pathName(path) { return path.split("/").filter(Boolean).pop() || path; }
function bytes(n) { if(typeof n!=="number")return "unknown size"; return new Intl.NumberFormat(undefined,{maximumFractionDigits:1}).format(n<1024?n:n<1048576?n/1024:n/1048576)+(n<1024?" B":n<1048576?" KB":" MB"); }
async function api(path, data) {
 const response=await fetch(base+"api/"+path,{method:data?"POST":"GET",headers:{"X-Session-Token":token,...(data?{"Content-Type":"application/json"}:{})},...(data?{body:JSON.stringify(data)}:{})});
 const result=await response.json(); if(!response.ok)throw new Error(result.error||"Local server refused the request"); return result;
}
function controls() { for(const id of ["refresh","adopt-open","save-open","status-refresh","history-refresh","init"]) {const el=$(id); if(el)el.disabled=state.busy||!state.project||(["save-open","status-refresh","history-refresh"].includes(id)&&!state.selected);} for(const e of document.querySelectorAll("form button[type=submit]"))e.disabled=state.busy; }
async function run(action, fields={}) {
 if(state.busy)throw new Error("A command is already running");
 state.busy=true; controls(); notice(labels[action]+"…");
 try {
  const {id}=await api("jobs",{action,project:state.project,store:state.store,...fields});
  for(;;) {
   const {jobs}=await api("jobs"); state.jobs=jobs; renderJobs();
   const job=jobs.find(j=>j.id===id); if(!job)throw new Error("Command result is no longer available");
   if(job.finished!==null) {
    if(job.state!=="succeeded") {const detail=job.result?.error?.message||job.result?.message||job.stderr||job.stdout||job.state; const error=new Error(`${labels[action]}: ${String(detail).slice(0,700)}`);error.job=job;throw error;}
    notice(labels[action]+" completed.","success"); return job.result;
   }
   const seconds=Math.max(0,Math.floor(Date.now()/1000-job.started)); notice(`${labels[action]} is running (${seconds}s). Results appear when the command finishes.`);
   await new Promise(resolve=>setTimeout(resolve,350));
  }
 } catch(error) {notice(error.message,"error");$("activity").hidden=false;throw error;}
 finally {state.busy=false;controls();}
}
function launch(task) {Promise.resolve().then(task).catch(error=>{notice(error.message,"error");});}
function renderJobs() {
 $("activity-count").textContent=String(state.jobs.length); const parent=$("jobs");const expanded=new Set([...parent.querySelectorAll("details[open]")].map(e=>e.dataset.id));parent.replaceChildren();
 for(const job of state.jobs) {
  const d=node("details","job");d.dataset.id=job.id;d.open=expanded.has(job.id);const s=node("summary");s.append(node("strong","",labels[job.action]||job.action),node("span","job-state "+job.state,job.state.replaceAll("_"," ")),node("time","",new Date(job.started*1000).toLocaleTimeString()));d.append(s);
  d.append(node("h3","","Exact argv"),node("pre","",JSON.stringify(job.argv)),node("h3","","Working directory"),node("pre","",job.cwd));
  if(job.exit_code!==null)d.append(node("p","subtle",`Exit code ${job.exit_code}`));
  for(const key of ["stdout","stderr"])if(job[key])d.append(node("h3","",key),node("pre","",job[key]));
  parent.append(d);
 }
}
async function refreshTrees() {
 const result=await run("workspaces"); const nav=$("trees");nav.replaceChildren();
 const project={name:pathName(state.project),path:state.project,project:true};
 const rows=[project,...(result?.workspaces||[])];
 if(result?.damaged?.length)notice(`${result.damaged.length} registry entries could not be read. See command activity.`,"error");
 for(const row of rows){const b=node("button","tree"+(state.selected?.path===row.path?" selected":""));b.type="button";b.append(node("strong","",row.name),node("span","",row.project?"Project directory":row.health||row.state||"Registered tree"));b.addEventListener("click",()=>launch(()=>selectTree(row)));nav.append(b);}
 if(!state.selected)state.selected=project;
 return rows;
}
async function selectTree(row) {
 if(state.busy)return;
 state.selected=row;state.checkpoint=null;$("recover-panel").hidden=true;
 $("tree-kind").textContent=row.project?"Project directory":"Registered working tree";$("tree-title").textContent=row.name;$("tree-path").textContent=row.path;
 for(const b of $("trees").querySelectorAll("button"))b.classList.toggle("selected",b.querySelector("strong").textContent===row.name);
 $("history").replaceChildren(node("p","empty small","Reading this tree's history…"));
 try{await refreshStatus();}catch(error){$("status").replaceChildren(node("p","empty small","Current files could not be fully checked. Read the command result in Activity."));}
 await refreshHistory();
}
async function refreshStatus(){const result=await run("status",{tree:state.selected.path});renderStatus(result);}
function renderStatus(result) {
 const target=$("status");target.replaceChildren();if(!result){target.append(node("p","empty small","The command returned no structured status. See Activity."));return;}
 const saved=result.saved||{};const words={saved:"Files match a saved checkpoint",unsaved:"Files have changed since the checkpoint",no_store:"No checkpoint store found",no_head:"No checkpoint saved yet",cannot_tell:"Some files could not be checked"};
 const banner=node("div","saved-banner");banner.append(node("span","saved-symbol",saved.state==="saved"?"✓":"▤"));const copy=node("div");copy.append(node("h3","",words[saved.state]||"Status returned"),node("p","subtle",saved.state==="unsaved"?`${saved.added} added, ${saved.modified} modified, ${saved.removed} removed`:saved.reason||"Save a checkpoint before making your next change."));if(saved.checkpoint)copy.append(node("code","path",saved.checkpoint.slice(0,16)));banner.append(copy);target.append(banner);
 const table=node("table","file-summary");table.setAttribute("aria-label","Observed file classes");
 for(const [key,label]of [["project_data","Project data"],["vcs_tracked","Unmodified Git-tracked files"],["ignored","Excluded by checkpoint policy"]]){const totals=result.classes?.[key];if(!totals)continue;const tr=node("tr");tr.append(node("td","",label),node("td","",`${totals.files} files · ${bytes(totals.bytes)}`));table.append(tr);}target.append(table);
 if(saved.sample?.length){const sample=node("div","sample-paths");sample.append(node("p","subtle","Changed paths (sample)"));for(const path of saved.sample)sample.append(node("code","",path));target.append(sample);}
 const p=result.policy;$("policy").textContent=p?`Capture policy: ${p.file||p.source||"reported by command"}. Inspect Activity for the complete policy and notices.`:"";
}
async function refreshHistory(){const result=await run("history",{ref:state.selected.project?"":state.selected.workspace_id});const parent=$("history");parent.replaceChildren();$("history-context").textContent=`${state.selected.name} · newest first, up to 50 checkpoints`;for(const row of result?.entries||[]){const b=node("button","checkpoint");b.type="button";b.append(node("strong","",row.message||"Checkpoint "+(row.short_serial||row.id?.slice(0,8)||"")),node("code","",row.id?.slice(0,12)||"Unknown ID"),node("span","",row.ts?new Date(row.ts).toLocaleString():row.state||"No timestamp"));b.disabled=row.state!=="present";b.addEventListener("click",()=>{state.checkpoint=row;for(const e of parent.children)e.classList.toggle("selected",e===b);$("recover-id").textContent=row.id;$("recover-panel").hidden=false;$("recovery-result").replaceChildren();$("out").value="";});parent.append(b);}if(!parent.children.length)parent.append(node("p","empty small","No checkpoints in this history. Save the tree to create one."));}
async function openProject(){state.project=$("project").value.trim();state.store=$("store").value.trim();state.selected=null;state.checkpoint=null;$("recover-panel").hidden=true;$("history").replaceChildren(node("p","empty small","History has not been read for this project."));$("history-context").textContent="Select a working tree to see its history.";$("policy").textContent="";$("tree-title").textContent=pathName(state.project);$("tree-path").textContent=state.project;controls();try{const rows=await refreshTrees();await selectTree(rows[0]);}catch(error){$("status").replaceChildren();const empty=node("div","empty");empty.append(node("h3","","Project has not been opened"),node("p","","Review the command error in Activity. If this is a new project, initialize its checkpoint store."));const button=node("button","secondary","Initialize checkpoint store");button.id="init";button.addEventListener("click",()=>launch(initialize));empty.append(button);$("status").append(empty);}}
async function initialize(){await run("initialize");await openProject();}
$("connect-form").addEventListener("submit",e=>{e.preventDefault();launch(openProject);});$("refresh").addEventListener("click",()=>launch(refreshTrees));$("status-refresh").addEventListener("click",()=>launch(refreshStatus));$("history-refresh").addEventListener("click",()=>launch(refreshHistory));$("init").addEventListener("click",()=>launch(initialize));
$("adopt-open").addEventListener("click",()=>$("adopt-dialog").showModal());$("adopt-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{$("adopt-dialog").close();await run("adopt",{tree:$("adopt-path").value.trim(),workspace:$("adopt-name").value.trim()});await refreshTrees();});});
$("save-open").addEventListener("click",()=>{$("save-context").textContent=`Save the current files in ${state.selected.path}. Files being edited concurrently may change during capture.`;$("message-label").hidden=!state.selected.project;$("save-dialog").showModal();});$("save-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{$("save-dialog").close();const selected=state.selected;const result=await run(selected.project?"save_project":"save_workspace",selected.project?{message:$("message").value}:{workspace:selected.workspace_id});await refreshStatus();await refreshHistory();notice(result?.unchanged?"The tree is unchanged; no new checkpoint was written.":"Checkpoint saved. History is refreshed.","success");});});
$("recover-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{$("recovery-result").replaceChildren();const result=await run("recover",{ref:state.checkpoint.id,out:$("out").value.trim()});$("recovery-result").textContent=result?`${result.files} files and ${result.links} links recovered (${bytes(result.bytes)}). Receipt reports ${result.corrupt} bad entries. Output: ${result.out}`:"Command completed without a structured receipt. Inspect Activity before relying on the copy.";});});
for(const b of document.querySelectorAll("[data-close]"))b.addEventListener("click",()=>$(b.dataset.close).close());$("activity-toggle").addEventListener("click",()=>$("activity").hidden=!$("activity").hidden);$("activity-close").addEventListener("click",()=>$("activity").hidden=true);
launch(async()=>{const session=await api("session");state.connected=true;$("connection").textContent="Connected";$("project").value=session.project;$("store").value=session.store;for(const [name,binary]of Object.entries(session.binaries)){const d=node("div","binary");d.append(node("strong","",name),node("code","",binary.path),node("code","","SHA-256 "+binary.sha256));$("binaries").append(d);}notice("Open the project to read working trees and checkpoint history.");state.project=session.project;state.store=session.store;controls();});
