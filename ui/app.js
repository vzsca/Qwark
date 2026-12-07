(() => {
"use strict";
const $=id=>document.getElementById(id);
const state={csrf:null,username:null,displayName:null,conversations:[],models:[],components:[],containers:[],modelContainers:{},pendingAction:null,active:null,requestId:null,generating:false,healthTimer:null};
function notice(message,visible=true){$("notice").textContent=message;$("notice").classList.toggle("hidden",!visible)}
function unlock(message=""){$("app").classList.add("hidden");$("unlock").classList.remove("hidden");$("auth-error").textContent=message}
function connected(){$("unlock").classList.add("hidden");$("app").classList.remove("hidden")}
function clearSession(){state.csrf=null;state.username=null;state.displayName=null;if(state.healthTimer){clearInterval(state.healthTimer);state.healthTimer=null}}
async function api(path,options={}){const method=(options.method||"GET").toUpperCase(),headers=new Headers(options.headers||{});if(!["GET","HEAD","OPTIONS"].includes(method)&&state.csrf)headers.set("X-QWARK-CSRF",state.csrf);if(options.body&&!(options.body instanceof FormData)&&!headers.has("Content-Type"))headers.set("Content-Type","application/json");const response=await fetch(path,{...options,method,headers,credentials:"same-origin"});if(response.status===401&&!path.startsWith("/v1/auth/")){clearSession();unlock("Your local session expired. Sign in again.");throw Error("Session expired")}if(!response.ok){let detail=response.statusText||"Request failed";try{const data=await response.json();detail=data.message||data.error||detail}catch{}throw Error(detail+" (HTTP "+response.status+")")}return response}
function bytes(n){if(!Number.isFinite(Number(n))||Number(n)<0)return "—";const units=["B","KB","MB","GB","TB"];let value=Number(n),i=0;while(value>=1024&&i<units.length-1){value/=1024;i++}return (i?value.toFixed(1):value.toFixed(0))+" "+units[i]}
function addMessage(role,content){$("welcome").classList.add("hidden");const row=document.createElement("article");row.className="message "+role;const badge=document.createElement("div");badge.className="message-badge";badge.textContent=role==="user"?"YOU":"Q";const body=document.createElement("div");body.className="message-content";body.textContent=content;row.append(badge,body);$("messages").append(row);$("messages").scrollTop=$("messages").scrollHeight;return body}
function renderConversations(){const root=$("conversation-list");root.replaceChildren();for(const c of state.conversations){const b=document.createElement("button");b.className="conversation-item"+(c.id===state.active?" active":"");b.textContent=c.title;b.title=c.title;b.addEventListener("click",()=>openConversation(c.id));root.append(b)}}
function renderModels(){
 const select=$("model-select"),selected=select.value;
 select.replaceChildren();
 if(!state.models.length){const option=document.createElement("option");option.value="";option.textContent="No models imported";select.append(option)}
 else for(const model of state.models){const option=document.createElement("option");option.value=model.id;option.textContent=model.name+" · "+bytes(model.size_bytes);select.append(option)}
 if(state.models.some(model=>model.id===selected))select.value=selected;
 const root=$("models-list");root.replaceChildren();
 if(!state.models.length){const empty=document.createElement("div");empty.className="empty-state compact";const icon=document.createElement("div");icon.className="empty-icon";icon.textContent="◈";const h=document.createElement("h2");h.textContent="No models imported";const p=document.createElement("p");p.textContent="Import a GGUF file to make it available for local inference.";empty.append(icon,h,p);root.append(empty)}
 for(const model of state.models){
  const card=document.createElement("article");card.className="model-card";
  const head=document.createElement("div");head.className="model-card-head";
  const icon=document.createElement("div");icon.className="model-card-icon";icon.textContent="◈";
  const title=document.createElement("div");title.className="model-card-title";
  const name=document.createElement("strong");name.textContent=model.name;
  const format=document.createElement("span");format.textContent=String(model.format||"GGUF").toUpperCase()+" · "+bytes(model.size_bytes);
  title.append(name,format);head.append(icon,title);
  const containerId=state.modelContainers[model.id],container=state.containers.find(item=>item.id===containerId);
  const running=!!container&&/running|up/i.test(String(container.state)+" "+String(container.status));
  const status=document.createElement("div");status.className="model-card-status";
  const dot=document.createElement("span");dot.className="status-dot"+(running?"":" idle");
  const label=document.createElement("span");label.textContent=running?"Inference running":container?"Container stopped":"Not loaded";
  status.append(dot,label);
  const meta=document.createElement("p");meta.className="model-card-meta";meta.textContent="SHA-256 "+(model.sha256?model.sha256.slice(0,16)+"…":"not available");
  const actions=document.createElement("div");actions.className="model-card-actions";
  const selectButton=document.createElement("button");selectButton.className="secondary-button";selectButton.textContent=select.value===model.id?"Selected":"Select";selectButton.disabled=select.value===model.id;selectButton.addEventListener("click",()=>{select.value=model.id;updateInferenceStatus();renderModels()});
  const runButton=document.createElement("button");runButton.className=running?"secondary-button":"primary";runButton.textContent=running?"Stop model":container?"Start model":"Load model";runButton.addEventListener("click",()=>changeModelState(model,containerId,running?"stop":"start").catch(error=>notice(error.message)));
  actions.append(selectButton,runButton);card.append(head,status,meta,actions);root.append(card);
 }
 updateInferenceStatus();
}
function updateInferenceStatus(){
 const selected=state.models.find(m=>m.id===$("model-select").value);
 const containerId=selected?state.modelContainers[selected.id]:null;
 const container=state.containers.find(c=>c.id===containerId);
 let label="No model loaded",tone="idle",health="No model";
 if(container&&/running|up/i.test(String(container.state)+" "+String(container.status))){label="Inference online · "+selected.name;tone="";health="Running"}
 else if(container&&/starting|created|restarting/i.test(String(container.state)+" "+String(container.status))){label="Model starting · "+selected.name;tone="warn";health="Starting"}
 else if(selected){label="Model off · "+selected.name;health=container?"Stopped":"Not loaded"}
 $("model-status-label").textContent=label;
 $("model-status").querySelector(".status-dot").className="status-dot "+tone;
 $("inference-status").textContent=health;
}
async function loadModels(){
 state.models=await(await api("/v1/models")).json();
 const entries=await Promise.all(state.models.map(async model=>{
  try{return [model.id,await(await api("/v1/models/"+encodeURIComponent(model.id)+"/container")).json()]}
  catch{return [model.id,null]}
 }));
 state.modelContainers=Object.fromEntries(entries.filter(([,id])=>id));
 renderModels();
}
async function loadConversations(){state.conversations=await(await api("/v1/conversations")).json();renderConversations()}
async function loadComponents(){state.components=await(await api("/v1/components")).json();renderComponents()}
function renderComponents(){for(const [kind,id,title,description] of [["tool","tools-list","No tools installed","Install a component with kind tool to see it here."],["skill","skills-list","No skills installed","Install a component with kind skill to see it here."]]){const root=$(id);root.replaceChildren();const items=state.components.filter(c=>String(c.kind).toLowerCase()===kind);if(!items.length){const card=document.createElement("div");card.className="empty-state compact";const icon=document.createElement("div");icon.className="empty-icon";icon.textContent=kind==="tool"?"⌘":"✳";const h=document.createElement("h2");h.textContent=title;const p=document.createElement("p");p.textContent=description;card.append(icon,h,p);root.append(card);continue}for(const c of items){const card=document.createElement("article");card.className="component-card";const h=document.createElement("strong");h.textContent=c.name;const p=document.createElement("p");p.textContent=c.description||"No description provided.";const meta=document.createElement("div");meta.className="component-meta";const v=document.createElement("span");v.textContent="v"+c.version;const runtime=document.createElement("span");runtime.textContent=String(c.runtime||"").replaceAll("_"," ");meta.append(v,runtime);card.append(h,p,meta);root.append(card)}}}
async function loadHealth(){const results=await Promise.allSettled([api("/health"),api("/v1/runtimes"),api("/v1/inference/containers")]);const coreOk=results[0].status==="fulfilled";$("core-status").textContent=coreOk?"Online":"Offline";$("core-dot").className="status-dot"+(coreOk?"":" bad");let runtimeLabel="Unavailable";if(results[1].status==="fulfilled"){const runtimes=await results[1].value.json();const available=runtimes.filter(r=>r.health==="available");runtimeLabel=available.length?available.map(r=>String(r.kind).toUpperCase()).join(", "):"No runtime"}$("runtime-status").textContent=runtimeLabel;if(results[2].status==="fulfilled")state.containers=await results[2].value.json();else state.containers=[];renderModels();const runtimeOk=runtimeLabel!=="Unavailable"&&runtimeLabel!=="No runtime";$("core-health").textContent=coreOk?(runtimeOk?"Healthy":"Degraded"):"Offline";$("core-health").style.color=coreOk?(runtimeOk?"var(--green)":"var(--amber)"):"var(--red)"}
async function loadSystem(){await Promise.allSettled([loadHealth(),loadComponents()])}
async function openConversation(id){const p=await(await api("/v1/conversations/"+encodeURIComponent(id))).json();state.active=id;$("messages").replaceChildren();$("welcome").classList.toggle("hidden",p.messages.length>0);$("view-title").textContent=p.conversation.title;showView("chat");for(const m of p.messages)addMessage(m.role==="user"?"user":"assistant",m.content);renderConversations()}
async function newConversation(){const c=await(await api("/v1/conversations",{method:"POST",body:JSON.stringify({title:"New conversation"})})).json();state.active=c.id;$("messages").replaceChildren();$("welcome").classList.remove("hidden");$("view-title").textContent="Chat";showView("chat");await loadConversations();$("message-input").focus()}
function showView(name){for(const view of ["chat","models","library","plugins","tools","skills"])$(view+"-view").classList.toggle("hidden",view!==name);document.querySelectorAll(".nav-item").forEach(b=>b.classList.toggle("active",b.dataset.view===name));if(name==="chat"&&state.active){const c=state.conversations.find(x=>x.id===state.active);$("view-title").textContent=c?.title||"Chat"}else $("view-title").textContent=name[0].toUpperCase()+name.slice(1)}
function generating(value){state.generating=value;$("send-message").disabled=value;$("cancel-generation").classList.toggle("hidden",!value)}
async function sendMessage(content){const modelId=$("model-select").value;if(!modelId){notice("Import a GGUF model with qwark models import before starting a conversation.");return}if(!state.active)await newConversation();notice("",false);addMessage("user",content);const output=addMessage("assistant","");$("message-input").value="";generating(true);try{const response=await api("/v1/conversations/"+encodeURIComponent(state.active)+"/messages",{method:"POST",body:JSON.stringify({model_id:modelId,content})});state.requestId=response.headers.get("x-qwark-request-id");const reader=response.body.getReader(),decoder=new TextDecoder();let buffer="";while(true){const part=await reader.read();if(part.done)break;buffer+=decoder.decode(part.value,{stream:true});let cut;while((cut=buffer.indexOf("\n\n"))!==-1){const block=buffer.slice(0,cut);buffer=buffer.slice(cut+2);const data=block.split("\n").filter(x=>x.startsWith("data:")).map(x=>x.slice(5).trim()).join("\n");if(!data)continue;const e=JSON.parse(data);if(e.type==="token")output.textContent+=e.content;if(e.type==="error")notice(e.message);if(e.type==="cancelled")notice("Generation stopped.");$("messages").scrollTop=$("messages").scrollHeight}}if(!output.textContent&&$("notice").classList.contains("hidden"))notice("Inference returned an empty response.");await loadConversations()}catch(error){notice(error.message)}finally{state.requestId=null;generating(false);loadHealth().catch(()=>{})}}
function setAuthMode(setup){
 $("auth-title").textContent=setup?"Create your Qwark account":"Welcome back";
 $("auth-description").textContent=setup?"Create the local owner account for this Qwark installation. Your credentials stay on this device.":"Sign in to your local Qwark owner account.";
 $("auth-display-group").classList.toggle("hidden",!setup);$("auth-display-name").required=setup;
 $("auth-confirm-group").classList.toggle("hidden",!setup);$("auth-confirm-password").required=setup;
 $("auth-password").autocomplete=setup?"new-password":"current-password";
 $("auth-confirm-password").value="";$("auth-error").textContent="";
 $("auth-submit").textContent=setup?"Create account":"Sign in";
 $("auth-footnote").textContent=setup?"One local owner account. No email or cloud account required.":"Your session is stored in a secure, HttpOnly local cookie.";
 unlock();
}
async function authMe(){
 const response=await fetch("/v1/auth/me",{credentials:"same-origin"});
 if(!response.ok)throw Error("No active session");
 const identity=await response.json();state.csrf=identity.csrf_token;state.username=identity.username;state.displayName=identity.display_name;
 $("account-name").textContent=identity.display_name;$("account-status").textContent=identity.username;
}
async function authInit(){
 clearSession();
 try{
  const response=await fetch("/v1/auth/status",{credentials:"same-origin"});
  if(!response.ok)throw Error("Qwark Core authentication is unavailable.");
  const status=await response.json();
  if(status.setup_required){setAuthMode(true);return}
  try{await authMe();await start()}catch{setAuthMode(false)}
 }catch(error){setAuthMode(false);$("auth-error").textContent=error.message}
}
$("auth-form").addEventListener("submit",async event=>{
 event.preventDefault();$("auth-error").textContent="";
 const setup=$("auth-confirm-group").classList.contains("hidden")===false;
 const username=$("auth-username").value.trim(),password=$("auth-password").value;
 if(setup&&password!==$("auth-confirm-password").value){$("auth-error").textContent="Passwords do not match.";return}
 const payload={username,password};if(setup)payload.display_name=$("auth-display-name").value.trim();
 const submit=$("auth-submit");submit.disabled=true;
 try{
  const response=await fetch(setup?"/v1/auth/register":"/v1/auth/login",{method:"POST",credentials:"same-origin",headers:{"Content-Type":"application/json"},body:JSON.stringify(payload)});
  if(response.status===409&&setup){setAuthMode(false);throw Error("A local account was created in another tab. Sign in with that account.")}
  if(!response.ok){let message=response.status===429?"Too many attempts. Wait five minutes before trying again.":response.status===409?"No local account is configured.":response.status===401?"Username or password is incorrect.":response.status===400?"Check the username, display name and password requirements.":"Authentication failed.";try{const data=await response.text();if(data&&!message)message=data}catch{}throw Error(message)}
  $("auth-password").value="";$("auth-confirm-password").value="";
  await authMe();await start();
 }catch(error){$("auth-error").textContent=error.message}
 finally{submit.disabled=false}
});
$("new-chat").addEventListener("click",()=>newConversation().catch(e=>notice(e.message)));
$("composer").addEventListener("submit",e=>{e.preventDefault();const content=$("message-input").value.trim();if(content&&!state.generating)sendMessage(content)});
$("message-input").addEventListener("keydown",e=>{if(e.key==="Enter"&&!e.shiftKey){e.preventDefault();$("composer").requestSubmit()}});
$("message-input").addEventListener("input",()=>{const t=$("message-input");t.style.height="auto";t.style.height=Math.min(t.scrollHeight,180)+"px"});
$("cancel-generation").addEventListener("click",async()=>{if(state.requestId)try{await api("/v1/chat/requests/"+encodeURIComponent(state.requestId),{method:"DELETE"})}catch(e){notice(e.message)}});
$("disconnect").addEventListener("click",async()=>{try{await api("/v1/auth/logout",{method:"POST"})}catch{}clearSession();authInit()});
$("refresh-chats").addEventListener("click",()=>loadConversations().catch(e=>notice(e.message)));
document.querySelectorAll("[data-view]").forEach(b=>b.addEventListener("click",()=>showView(b.dataset.view)));
document.querySelectorAll("[data-prompt]").forEach(b=>b.addEventListener("click",()=>{$("message-input").value=b.dataset.prompt;$("message-input").focus()}));
$("model-select").addEventListener("change",()=>{updateInferenceStatus();renderModels()});
$("model-import-form").addEventListener("submit",importModel);
$("refresh-models").addEventListener("click",()=>loadModels().catch(error=>notice(error.message)));
$("approval-form").addEventListener("submit",async event=>{
 event.preventDefault();
 const pending=state.pendingAction;if(!pending)return;
 const submit=$("approval-submit");submit.disabled=true;$("approval-error").textContent="";
 try{
  await api("/v1/approvals/"+encodeURIComponent(pending.approval.id)+"/approve",{method:"POST",body:JSON.stringify({confirmation_code:$("approval-code").value.trim()})});
  await pending.execute();
  $("approval-dialog").close();state.pendingAction=null;pending.resolve(true);
 }catch(error){$("approval-error").textContent=error.message}
 finally{submit.disabled=false}
});
$("approval-dialog").addEventListener("cancel",()=>{const pending=state.pendingAction;state.pendingAction=null;if(pending)pending.resolve(false)});
$("approval-cancel").addEventListener("click",()=>{
 $("approval-dialog").close();const pending=state.pendingAction;state.pendingAction=null;if(pending)pending.resolve(false);
});
$("account-menu").addEventListener("click",()=>notice("Signed in as "+(state.displayName||state.username||"local owner")+". Your account and sessions are stored locally."));
$("offer-button").addEventListener("click",()=>notice("Qwark offers and subscription features are not available in this development build."));
async function start(){connected();try{await Promise.all([loadModels(),loadConversations(),loadSystem()]);if(state.conversations.length)await openConversation(state.conversations[0].id);state.healthTimer=setInterval(()=>loadSystem().catch(()=>{}),10000)}catch(e){notice(e.message)}}
authInit();
})();