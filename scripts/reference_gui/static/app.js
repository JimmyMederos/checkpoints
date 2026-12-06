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
function lifecycleModel(row) {
 const linked = row.backend === "broker-linked-prototype";
 const reclaim = row.reclaim || {};
 const recorded = row.state || "unknown";
 const restricted = !row.project && (recorded !== "ready" || row.health !== "ok" || linked);
 const titles = {preserved:"Workspace preserved",reclaiming:"Workspace operation incomplete",reclaimed:"Workspace reclaimed",damaged:"Workspace record damaged"};
 const descriptions = {
  preserved:"This workspace was preserved. Its recorded rescue remains available; this view does not claim that its original path is complete.",
  reclaiming:"An operation is incomplete. Files may have moved or been removed. Inspect the recorded phase and rescue before relying on the original path.",
  reclaimed:"This workspace has been reclaimed. Use its recorded rescue to recover a separate file copy.",
  damaged:"The registry entry could not be read. No save, file status or recovery reference can be inferred from it."
 };
 const exact = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value) ? value : null;
 return {
  restricted, linked, state:recorded,
  title:titles[recorded] || (linked ? "Linked workspace record" : "Working tree unavailable"),
  description:descriptions[recorded] || "This record is not available for ordinary save and file-status actions. Inspect its recorded health and rescue references.",
  checkpoint:exact(reclaim.rescue_checkpoint),
  head:typeof row.rescue_head === "string" ? row.rescue_head : null,
  note:typeof reclaim.note === "string" ? reclaim.note : null,
  details:[
   ["Registry state",recorded], ["Recorded phase",reclaim.phase], ["Operation",reclaim.op],
   ["Recorded artifact location",reclaim.trash_path], ["Path health",row.health],
   ["Started",reclaim.started_at], ["Completed",reclaim.reclaimed_at],
   ["Registry file",row.damage?.file], ["Read failure",row.damage?.reason]
  ].filter(([,value]) => value !== undefined && value !== null && value !== "")
 };
}
function rowKey(row) { return row.workspace_id || row.path || row.damage?.file || row.name; }
function controls() {
 const restricted = state.selected && lifecycleModel(state.selected).restricted;
 for(const id of ["refresh","adopt-open","save-open","status-refresh","history-refresh","init"]) {
  const el=$(id);
  if(el) el.disabled=state.busy || !state.project ||
   (["save-open","status-refresh","history-refresh"].includes(id) && (!state.selected || restricted));
 }
 for(const e of document.querySelectorAll("form button[type=submit]"))e.disabled=state.busy;
}
function chooseRecovery(row, button=null) {
 state.checkpoint=row;
 for(const e of $("history").children)e.classList.toggle("selected",e===button);
 $("recover-id").textContent=row.id;
 $("recovery-scope").textContent="Ordinary file recovery copies archived files and links into a fresh directory. It does not reconstruct or relocate a usable Git repository.";
 $("recover-panel").hidden=false;
 $("recovery-result").replaceChildren();
 $("out").value="";
}
function renderLifecycle(row, model) {
 const target=$("status");target.replaceChildren();$("status-title").textContent="Workspace lifecycle";$("policy").textContent="";
 const banner=node("div","saved-banner lifecycle-banner");
 banner.append(node("span","saved-symbol","▤"));
 const intro=node("div");intro.append(node("h3","",model.title),node("p","subtle",model.description));
 banner.append(intro);target.append(banner);
 if(model.note)target.append(node("p","lifecycle-note",model.note));
 const details=node("dl","lifecycle-details");
 for(const [label,value] of model.details)details.append(node("dt","",label),node("dd","",String(value)));
 if(model.head)details.append(node("dt","","Recorded rescue head"),node("dd","path",model.head));
 if(model.checkpoint)details.append(node("dt","",model.linked?"Retained worktree checkpoint":"Original rescue checkpoint"),node("dd","path",model.checkpoint));
 target.append(details);
 const history=$("history");history.replaceChildren();$("history-title").textContent="Recorded rescue";
 $("history-context").textContent="References from the workspace registry. No new snapshot has been created.";
 if(model.linked) {
  history.append(node("h3","","Linked Git recovery needs both archives"));
  if(model.checkpoint)history.append(node("p","subtle","Retained worktree checkpoint"),node("code","path",model.checkpoint));
  history.append(node("p","lifecycle-note","The registry records the worktree rescue but does not include the common Git checkpoint. The linked prototype tools are not on main: build them from tag archive/prototypes-2026-11-02 (in the project's private archive repository), then read the operation journal with its linked status command to obtain both immutable checkpoint IDs and the worktree ID."));
  history.append(node("pre","","linked_transaction status /absolute/request.json"));
  history.append(node("p","subtle","Then use the documented independent linked bundle recovery command. Ordinary file recovery does not create a usable linked Git repository. This interface does not run privileged lifecycle or bundle commands."));
  history.append(node("p","subtle","Bundle command template; fill the IDs and worktree name from linked status:"));
  history.append(node("pre","","linked_archive_recover bundle --store STORE --worktree-checkpoint WORKTREE_CHECKPOINT --common-checkpoint COMMON_CHECKPOINT --worktree-id WORKTREE_ID --out NEW_BUNDLE"));
  history.append(node("code","path","archive/prototypes-2026-11-02: docs/MANAGED-WORKFLOW.md"));
  return;
 }
 if(model.checkpoint) {
  const rescue=node("button","checkpoint");rescue.type="button";
  rescue.append(node("strong","","Original file rescue"),node("code","path",model.checkpoint),node("span","","Recover files into a fresh directory"));
  rescue.addEventListener("click",()=>chooseRecovery({id:model.checkpoint},rescue));history.append(rescue);
  history.append(node("p","subtle","File-only recovery does not reconstruct a Git repository or resume the interrupted operation."));
 } else {
  history.append(node("p","empty small","No immutable rescue checkpoint is recorded in this entry. Inspect its recorded rescue head and the operation record before selecting a recovery reference."));
 }
}
async function run(action, fields={}) {
 if(state.busy)throw new Error("A command is already running");
 state.busy=true; controls(); notice(labels[action]+"…");
 try {
  const {id}=await api("jobs",{action,project:state.project,store:state.store,...fields});
  for(;;) {
   const {jobs}=await api("jobs"); state.jobs=jobs; renderJobs();
   const job=jobs.find(j=>j.id===id); if(!job)throw new Error("Command result is no longer available");
   if(job.finished!==null) {
    if(job.state==="cannot_tell" && ((action==="workspaces" && Array.isArray(job.result?.workspaces)) || (action==="status" && job.result?.verdict==="cannot_tell"))) {notice("Some paths or registry entries could not be read. Inspect the reported details before relying on this result.","error");return job.result;}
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
 const damaged=(result?.damaged||[]).map(row=>({name:"Damaged registry entry",state:"damaged",health:"unreadable",damage:row}));
 const rows=[project,...(result?.workspaces||[]),...damaged];
 if(result?.damaged?.length)notice(`${result.damaged.length} registry entries could not be read. See command activity.`,"error");
 for(const row of rows){const b=node("button","tree"+(state.selected&&rowKey(state.selected)===rowKey(row)?" selected":""));b.type="button";b.dataset.key=rowKey(row);b.append(node("strong","",row.name),node("span","",row.project?"Project directory":lifecycleModel(row).restricted?row.state||"Unavailable":row.health||"Registered tree"));b.addEventListener("click",()=>launch(()=>selectTree(row)));nav.append(b);}
 if(!state.selected)state.selected=project;
 else state.selected=rows.find(row=>rowKey(row)===rowKey(state.selected))||project;
 controls();
 return rows;
}
async function selectTree(row) {
 if(state.busy)return;
 state.selected=row;state.checkpoint=null;$("recover-panel").hidden=true;
 const lifecycle=lifecycleModel(row);
 $("tree-kind").textContent=row.project?"Project directory":lifecycle.restricted?"Workspace lifecycle":"Registered working tree";$("tree-title").textContent=row.name;$("tree-path").textContent=row.path||row.damage?.file||"Original path unavailable";
 for(const b of $("trees").querySelectorAll("button"))b.classList.toggle("selected",b.dataset.key===rowKey(row));
 controls();
 if(lifecycle.restricted){renderLifecycle(row,lifecycle);notice(lifecycle.title+". Save and file-status actions are unavailable; inspect the recorded rescue.");return;}
 $("history-title").textContent="Checkpoint history";
 $("history").replaceChildren(node("p","empty small","Reading this tree's history…"));
 let statusResult;
 try{statusResult=await refreshStatus();}catch(error){$("status").replaceChildren(node("p","empty small","Current files could not be fully checked. Read the command result in Activity."));}
 await refreshHistory();
 if(statusResult?.verdict==="cannot_tell")notice("Some current files could not be checked. Inspect the listed paths and Activity before relying on this status.","error");
}
async function refreshStatus(){if(!state.selected||lifecycleModel(state.selected).restricted)return;const result=await run("status",{tree:state.selected.path});renderStatus(result);return result;}
function renderStatus(result) {
 $("status-title").textContent="Current files";
 const target=$("status");target.replaceChildren();if(!result){target.append(node("p","empty small","The command returned no structured status. See Activity."));return;}
 const saved=result.saved||{};const words={saved:"Files match a saved checkpoint",unsaved:"Files have changed since the checkpoint",no_store:"No checkpoint store found",no_head:"No checkpoint saved yet",cannot_tell:"Some files could not be checked"};
 const banner=node("div","saved-banner");banner.append(node("span","saved-symbol",saved.state==="saved"?"✓":"▤"));const copy=node("div");copy.append(node("h3","",words[saved.state]||"Status returned"),node("p","subtle",saved.state==="unsaved"?`${saved.added} added, ${saved.modified} modified, ${saved.removed} removed`:saved.reason||"Save a checkpoint before making your next change."));if(saved.checkpoint)copy.append(node("code","path",saved.checkpoint.slice(0,16)));banner.append(copy);target.append(banner);
 const table=node("table","file-summary");table.setAttribute("aria-label","Observed file classes");
 for(const [key,label]of [["project_data","Project data"],["vcs_tracked","Unmodified Git-tracked files"],["ignored","Excluded by checkpoint policy"]]){const totals=result.classes?.[key];if(!totals)continue;const tr=node("tr");tr.append(node("td","",label),node("td","",`${totals.files} files · ${bytes(totals.bytes)}`));table.append(tr);}target.append(table);
 if(saved.sample?.length){const sample=node("div","sample-paths");sample.append(node("p","subtle","Changed paths (sample)"));for(const path of saved.sample)sample.append(node("code","",path));target.append(sample);}
 const p=result.policy;$("policy").textContent=p?`Capture policy: ${p.file||p.source||"reported by command"}; ${p.patterns} patterns${p.inherited?" (inherited from project)":""}. ${p.warning||p.note||""} Git's .gitignore does not control checkpoint selection.`:"";
 for(const [label,paths] of [["Protected metadata (never saved)",result.protected?.paths],["Separate mounts (not saved)",result.mounts?.paths],["Excluded roots (largest reported)",result.classes?.ignored?.largest?.map(row=>row.path)],["Could not check",result.classes?.cannot_tell?.paths?.map(row=>`${row.path} (${row.code})`)]]) {
  if(!paths?.length)continue;
  const details=node("div","sample-paths");details.append(node("p","subtle",label));for(const path of paths)details.append(node("code","",path));target.append(details);
 }
}
function showSaveResult(result, statusResult) {
 const notices=result?.notices||[];
 if(notices.length) {
  const details=node("div","sample-paths");details.append(node("h3","","Capture notices"));
  for(const item of notices){details.append(node("p","",item.code||"Capture notice"));for(const row of item.rows||[])details.append(node("code","",`${row.path} (${row.kind})`));}
  $("status").append(details);
 }
 const message=result?.checkpoint_id?(result.unchanged?"The selected files are unchanged; no new checkpoint was written.":"Checkpoint saved. History is refreshed."):"Command completed without a structured save receipt. Inspect Activity before relying on this save.";
 const warning=(notices.length?" Capture notices were reported; inspect the listed paths and Activity before relying on this save.":"")+(statusResult?.verdict==="cannot_tell"?" Some current files could not be checked; the saved checkpoint does not establish their current state.":"");
 notice(message+warning,warning||!result?.checkpoint_id?"error":"success");
}
async function refreshHistory(){if(!state.selected||lifecycleModel(state.selected).restricted)return;const result=await run("history",{ref:state.selected.project?"":state.selected.workspace_id});const parent=$("history");parent.replaceChildren();$("history-context").textContent=`${state.selected.name} · newest first, up to 50 checkpoints`;for(const row of result?.entries||[]){const b=node("button","checkpoint");b.type="button";b.append(node("strong","",row.message||"Checkpoint "+(row.short_serial||row.id?.slice(0,8)||"")),node("code","",row.id?.slice(0,12)||"Unknown ID"),node("span","",row.ts?new Date(row.ts).toLocaleString():row.state||"No timestamp"));b.disabled=row.state!=="present";b.addEventListener("click",()=>chooseRecovery(row,b));parent.append(b);}if(!parent.children.length)parent.append(node("p","empty small","No checkpoints in this history. Save the tree to create one."));}
async function openProject(){state.project=$("project").value.trim();state.store=$("store").value.trim();state.selected=null;state.checkpoint=null;$("recover-panel").hidden=true;$("history").replaceChildren(node("p","empty small","History has not been read for this project."));$("history-context").textContent="Select a working tree to see its history.";$("policy").textContent="";$("tree-title").textContent=pathName(state.project);$("tree-path").textContent=state.project;controls();try{const rows=await refreshTrees();await selectTree(rows[0]);}catch(error){$("status").replaceChildren();const empty=node("div","empty");empty.append(node("h3","","Project has not been opened"),node("p","","Review the command error in Activity. If this is a new project, initialize its checkpoint store."));const button=node("button","secondary","Initialize checkpoint store");button.id="init";button.addEventListener("click",()=>launch(initialize));empty.append(button);$("status").append(empty);}}
async function initialize(){await run("initialize");await openProject();}
$("connect-form").addEventListener("submit",e=>{e.preventDefault();launch(openProject);});$("refresh").addEventListener("click",()=>launch(async()=>{await refreshTrees();await selectTree(state.selected);}));$("status-refresh").addEventListener("click",()=>launch(refreshStatus));$("history-refresh").addEventListener("click",()=>launch(refreshHistory));$("init").addEventListener("click",()=>launch(initialize));
$("adopt-open").addEventListener("click",()=>$("adopt-dialog").showModal());$("adopt-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{$("adopt-dialog").close();await run("adopt",{tree:$("adopt-path").value.trim(),workspace:$("adopt-name").value.trim()});await refreshTrees();});});
$("save-open").addEventListener("click",()=>{if(!state.selected||lifecycleModel(state.selected).restricted)return;$("save-context").textContent=`Save the current files in ${state.selected.path}. Files being edited concurrently may change during capture. Review the capture policy and exclusions shown under Current files.`;$("message-label").hidden=!state.selected.project;$("save-dialog").showModal();});$("save-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{$("save-dialog").close();const selected=state.selected;if(!selected||lifecycleModel(selected).restricted)return;const result=await run(selected.project?"save_project":"save_workspace",selected.project?{message:$("message").value}:{workspace:selected.workspace_id});const statusResult=await refreshStatus();await refreshHistory();showSaveResult(result,statusResult);});});
$("recover-form").addEventListener("submit",e=>{e.preventDefault();launch(async()=>{if(!state.checkpoint)return;$("recovery-result").replaceChildren();const result=await run("recover",{ref:state.checkpoint.id,out:$("out").value.trim()});$("recovery-result").textContent=result?`${result.files} files and ${result.links} links recovered (${bytes(result.bytes)}). Receipt reports ${result.corrupt} bad entries. Output: ${result.out}`:"Command completed without a structured receipt. Inspect Activity before relying on the copy.";});});
for(const b of document.querySelectorAll("[data-close]"))b.addEventListener("click",()=>$(b.dataset.close).close());$("activity-toggle").addEventListener("click",()=>$("activity").hidden=!$("activity").hidden);$("activity-close").addEventListener("click",()=>$("activity").hidden=true);
launch(async()=>{const session=await api("session");state.connected=true;$("connection").textContent="Connected";$("project").value=session.project;$("store").value=session.store;for(const [name,binary]of Object.entries(session.binaries)){const d=node("div","binary");d.append(node("strong","",name),node("code","",binary.path),node("code","","SHA-256 "+binary.sha256));$("binaries").append(d);}notice("Open the project to read working trees and checkpoint history.");state.project=session.project;state.store=session.store;controls();});
