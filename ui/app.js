(() => {
"use strict";
const $=id=>document.getElementById(id);
const state={token:sessionStorage.getItem("qwark_token"),csrf:sessionStorage.getItem("qwark_csrf"),conversations:[],models:[],components:[],containers:[],modelContainers:{},pendingAction:null,active:null,requestId:null,generating:false,healthTimer:null};
function notice(message,visible=true){$("notice").textContent=message;$("notice").classList.toggle("hidden",!visible)}
function unlock(message=""){$("app").classList.add("hidden");$("unlock").classList.remove("hidden");$("pairing-error").textContent=message}
function connected(){$("unlock").classList.add("hidden");$("app").classList.remove("hidden")}
function clearSession(){state.token=null;state.csrf=null;sessionStorage.removeItem("qwark_token");sessionStorage.removeItem("qwark_csrf");if(state.healthTimer)clearInterval(state.healthTimer)}
async function api(path,options={}){const method=(options.method||"GET").toUpperCase(),headers=new Headers(options.headers||{});if(state.token)headers.set("Authorization","Bearer "+state.token);if(!["GET","HEAD","OPTIONS"].includes(method)&&state.csrf)headers.set("X-QWARK-CSRF",state.csrf);if(options.body&&!(options.body instanceof FormData)&&!headers.has("Content-Type"))headers.set("Content-Type","application/json");const response=await fetch(path,{...options,method,headers});if(response.status===401&&!path.startsWith("/v1/session")){clearSession();unlock("Your local session expired. Pair this browser again.");throw Error("Session expired")}if(!response.ok){let detail=response.statusText||"Request failed";try{const data=await response.json();detail=data.message||data.error||detail}catch{}throw Error(detail+" (HTTP "+response.status+")")}return response}
async function pair(code){const response=await fetch("/v1/session",{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify({pairing_code:code})});if(!response.ok)throw Error(response.status===429?"Too many attempts. Wait a minute before trying again.":"Pairing code is invalid or has already been used.");const credentials=await response.json();state.token=credentials.token;state.csrf=credentials.csrf_token;sessionStorage.setItem("qwark_token",state.token);sessionStorage.setItem("qwark_csrf",state.csrf)}
function bytes(n){if(!Number.isFinite(Number(n))||Number(n)<0)return "—";const units=["B","KB","MB","GB","TB"];let value=Number(n),i=0;while(value>=1024&&i<units.length-1){value/=1024;i++}return (i?value.toFixed(1):value.toFixed(0))+" "+units[i]}
function addMessage(role,content){$("welcome").classList.add("hidden");const row=document.createElement("article");row.className="message "+role;const badge=document.createElement("div");badge.className="message-badge";badge.textContent=role==="user"?"YOU":"Q";const body=document.createElement("div");body.className="message-content";body.textContent=content;row.append(badge,body);$("messages").append(row);$("messages").scrollTop=$("messages").scrollHeight;return body}
function renderConversations(){const root=$("conversation-list");root.replaceChildren();for(const c of state.conversations){const b=document.createElement("button");b.className="conversation-item"+(c.id===state.active?" active":"");b.textContent=c.title;b.title=c.title;b.addEventListener("click",()=>openConversation(c.id));root.append(b)}}
function renderModels(){const select=$("model-select");select.replaceChildren();if(!state.models.length){const option=document.createElement("option");option.value="";option.textContent="No models imported";select.append(option)}else for(const model of state.models){const option=document.createElement("option");option.value=model.id;option.textContent=model.name+" · "+bytes(model.size_bytes);select.append(option)}updateInferenceStatus()}
function updateInferenceStatus(){const active=state.containers.find(c=>/running|up/i.test(c.state+" "+c.status));const starting=state.containers.find(c=>/starting|created|restarting/i.test(c.state+" "+c.status));const selected=state.models.find(m=>m.id===$("model-select").value);let label="No model loaded",tone="idle",health="No model";if(active){label="Inference online";tone="";health="Running"}else if(starting){label="Model starting";tone="warn";health="Starting"}else if(selected){label="Model off · "+selected.name;health="Stopped"}$("model-status-label").textContent=label;$("model-status").querySelector(".status-dot").className="status-dot "+tone;$("inference-status").textContent=health}
async function loadModels(){state.models=await(await api("/v1/models")).json();renderModels()}
async function confirmApproval(approval,title,execute){
 return new Promise(resolve=>{
  state.pendingAction={approval,execute,resolve};
  $("approval-title").textContent=title;
  $("approval-summary").textContent=approval.summary||"A protected local inference action was requested.";
  $("approval-code").value="";
  $("approval-error").textContent="";
  $("approval-dialog").showModal();
  $("approval-code").focus();
 });
}
async function changeModelState(model,containerId,operation){
 if(!containerId){
  const payload={model_id:model.id,preset:"balanced"};
  const approval=await(await api("/v1/inference/requests",{method:"POST",body:JSON.stringify(payload)})).json();
  await confirmApproval(approval,"Create inference container",async()=>{
   const result=await(await api("/v1/inference/requests/"+encodeURIComponent(approval.id)+"/execute",{method:"POST",body:JSON.stringify(payload)})).json();
   state.modelContainers[model.id]=result.container_id;
   await loadModels();
   await loadHealth();
  });
  return;
 }
 const requestPath="/v1/inference/containers/"+encodeURIComponent(containerId)+"/"+operation+"/requests";
 const approval=await(await api(requestPath,{method:"POST"})).json();
 await confirmApproval(approval,operation==="start"?"Start inference container":"Stop inference container",async()=>{
  await api("/v1/inference/containers/"+encodeURIComponent(containerId)+"/"+operation+"/execute",{method:"POST",body:JSON.stringify({approval_id:approval.id})});
  await loadHealth();
  await loadModels();
 });
}
async function importModel(event){
 event.preventDefault();
 const file=$("model-file").files[0];
 if(!file)return;
 if(!file.name.toLowerCase().endsWith(".gguf")){
  $("model-import-status").textContent="Only GGUF files are supported.";
  return;
 }
 const submit=$("model-import-submit");
 submit.disabled=true;
 submit.textContent="Importing…";
 $("model-import-status").textContent="Copying and verifying "+file.name+" ("+bytes(file.size)+"). Keep Qwark running.";
 try{
  const form=new FormData();
  form.append("file",file,file.name);
  const response=await api("/v1/models/import",{method:"POST",body:form});
  const model=await response.json();
  $("model-import-status").textContent="Imported "+model.name+" successfully.";
  $("model-file").value="";
  await loadModels();
  $("model-select").value=model.id;
  updateInferenceStatus();
  renderModels();
 }catch(error){
  $("model-import-status").textContent=error.message;
 }finally{
  submit.disabled=false;
  submit.textContent="Import model";
 }
}
async function loadConversations(){state.conversations=await(await api("/v1/conversations")).json();renderConversations()}
async function loadComponents(){state.components=await(await api("/v1/components")).json();renderComponents()}
function renderComponents(){for(const [kind,id,title,description] of [["tool","tools-list","No tools installed","Install a component with kind tool to see it here."],["skill","skills-list","No skills installed","Install a component with kind skill to see it here."]]){const root=$(id);root.replaceChildren();const items=state.components.filter(c=>String(c.kind).toLowerCase()===kind);if(!items.length){const card=document.createElement("div");card.className="empty-state compact";const icon=document.createElement("div");icon.className="empty-icon";icon.textContent=kind==="tool"?"⌘":"✳";const h=document.createElement("h2");h.textContent=title;const p=document.createElement("p");p.textContent=description;card.append(icon,h,p);root.append(card);continue}for(const c of items){const card=document.createElement("article");card.className="component-card";const h=document.createElement("strong");h.textContent=c.name;const p=document.createElement("p");p.textContent=c.description||"No description provided.";const meta=document.createElement("div");meta.className="component-meta";const v=document.createElement("span");v.textContent="v"+c.version;const runtime=document.createElement("span");runtime.textContent=String(c.runtime||"").replaceAll("_"," ");meta.append(v,runtime);card.append(h,p,meta);root.append(card)}}}
async function loadHealth(){const results=await Promise.allSettled([api("/health"),api("/v1/runtimes"),api("/v1/inference/containers")]);const coreOk=results[0].status==="fulfilled";$("core-status").textContent=coreOk?"Online":"Offline";$("core-dot").className="status-dot"+(coreOk?"":" bad");let runtimeLabel="Unavailable";if(results[1].status==="fulfilled"){const runtimes=await results[1].value.json();const available=runtimes.filter(r=>r.health==="available");runtimeLabel=available.length?available.map(r=>String(r.kind).toUpperCase()).join(", "):"No runtime"}$("runtime-status").textContent=runtimeLabel;if(results[2].status==="fulfilled")state.containers=await results[2].value.json();else state.containers=[];updateInferenceStatus();const runtimeOk=runtimeLabel!=="Unavailable"&&runtimeLabel!=="No runtime";$("core-health").textContent=coreOk?(runtimeOk?"Healthy":"Degraded"):"Offline";$("core-health").style.color=coreOk?(runtimeOk?"var(--green)":"var(--amber)"):"var(--red)"}
async function loadSystem(){await Promise.allSettled([loadHealth(),loadComponents()])}
async function openConversation(id){const p=await(await api("/v1/conversations/"+encodeURIComponent(id))).json();state.active=id;$("messages").replaceChildren();$("welcome").classList.toggle("hidden",p.messages.length>0);$("view-title").textContent=p.conversation.title;showView("chat");for(const m of p.messages)addMessage(m.role==="user"?"user":"assistant",m.content);renderConversations()}
async function newConversation(){const c=await(await api("/v1/conversations",{method:"POST",body:JSON.stringify({title:"New conversation"})})).json();state.active=c.id;$("messages").replaceChildren();$("welcome").classList.remove("hidden");$("view-title").textContent="Chat";showView("chat");await loadConversations();$("message-input").focus()}
function showView(name){for(const view of ["chat","models","library","plugins","tools","skills"])$(view+"-view").classList.toggle("hidden",view!==name);document.querySelectorAll(".nav-item").forEach(b=>b.classList.toggle("active",b.dataset.view===name));if(name==="chat"&&state.active){const c=state.conversations.find(x=>x.id===state.active);$("view-title").textContent=c?.title||"Chat"}else $("view-title").textContent=name[0].toUpperCase()+name.slice(1)}
function generating(value){state.generating=value;$("send-message").disabled=value;$("cancel-generation").classList.toggle("hidden",!value)}
async function sendMessage(content){const modelId=$("model-select").value;if(!modelId){notice("Import a GGUF model with qwark models import before starting a conversation.");return}if(!state.active)await newConversation();notice("",false);addMessage("user",content);const output=addMessage("assistant","");$("message-input").value="";generating(true);try{const response=await api("/v1/conversations/"+encodeURIComponent(state.active)+"/messages",{method:"POST",body:JSON.stringify({model_id:modelId,content})});state.requestId=response.headers.get("x-qwark-request-id");const reader=response.body.getReader(),decoder=new TextDecoder();let buffer="";while(true){const part=await reader.read();if(part.done)break;buffer+=decoder.decode(part.value,{stream:true});let cut;while((cut=buffer.indexOf("\n\n"))!==-1){const block=buffer.slice(0,cut);buffer=buffer.slice(cut+2);const data=block.split("\n").filter(x=>x.startsWith("data:")).map(x=>x.slice(5).trim()).join("\n");if(!data)continue;const e=JSON.parse(data);if(e.type==="token")output.textContent+=e.content;if(e.type==="error")notice(e.message);if(e.type==="cancelled")notice("Generation stopped.");$("messages").scrollTop=$("messages").scrollHeight}}if(!output.textContent&&$("notice").classList.contains("hidden"))notice("Inference returned an empty response.");await loadConversations()}catch(error){notice(error.message)}finally{state.requestId=null;generating(false);loadHealth().catch(()=>{})}}
$("pairing-form").addEventListener("submit",async e=>{e.preventDefault();$("pairing-error").textContent="";try{await pair($("pairing-code").value.trim());$("pairing-code").value="";await start()}catch(error){$("pairing-error").textContent=error.message}});
$("new-chat").addEventListener("click",()=>newConversation().catch(e=>notice(e.message)));
$("composer").addEventListener("submit",e=>{e.preventDefault();const content=$("message-input").value.trim();if(content&&!state.generating)sendMessage(content)});
$("message-input").addEventListener("keydown",e=>{if(e.key==="Enter"&&!e.shiftKey){e.preventDefault();$("composer").requestSubmit()}});
$("message-input").addEventListener("input",()=>{const t=$("message-input");t.style.height="auto";t.style.height=Math.min(t.scrollHeight,180)+"px"});
$("cancel-generation").addEventListener("click",async()=>{if(state.requestId)try{await api("/v1/chat/requests/"+encodeURIComponent(state.requestId),{method:"DELETE"})}catch(e){notice(e.message)}});
$("disconnect").addEventListener("click",async()=>{try{await api("/v1/session",{method:"DELETE"})}catch{}clearSession();unlock()});
$("refresh-chats").addEventListener("click",()=>loadConversations().catch(e=>notice(e.message)));
document.querySelectorAll("[data-view]").forEach(b=>b.addEventListener("click",()=>showView(b.dataset.view)));
document.querySelectorAll("[data-prompt]").forEach(b=>b.addEventListener("click",()=>{$("message-input").value=b.dataset.prompt;$("message-input").focus()}));
$("model-select").addEventListener("change",updateInferenceStatus);
$("account-menu").addEventListener("click",()=>notice("Qwark currently uses a local operator session. Persistent user accounts and cloud profiles are not implemented yet."));
$("offer-button").addEventListener("click",()=>notice("Qwark offers and subscription features are not available in this development build."));
async function start(){connected();try{await Promise.all([loadModels(),loadConversations(),loadSystem()]);if(state.conversations.length)await openConversation(state.conversations[0].id);state.healthTimer=setInterval(()=>loadSystem().catch(()=>{}),10000)}catch(e){notice(e.message)}}
if(state.token&&state.csrf)start().catch(()=>{clearSession();unlock()});else unlock();
})();