let latestStreams = [];
let historyIn = new Array(60).fill(0);
let historyOut = new Array(60).fill(0);
function showToast(msg) {
const el = document.getElementById('toast');
el.textContent = msg;
el.classList.add('show');
setTimeout(() => el.classList.remove('show'), 2600);
}
function switchTab(name, btn, skipHash) {
const pane = document.getElementById('tab-' + name);
if (!pane) name = 'streams';
document.querySelectorAll('.tab-pane').forEach(p => p.classList.remove('active'));
document.querySelectorAll('.nav-item').forEach(b => b.classList.remove('active'));
document.getElementById('tab-' + name).classList.add('active');
const activeBtn = btn || document.querySelector(`.nav-item[data-tab="${name}"]`);
if (activeBtn) activeBtn.classList.add('active');
if (!skipHash && window.location.hash !== `#/${name}`) {
window.location.hash = `#/${name}`;
}
const titles = {
streams: 'Media & Live Streams',
dvr: 'DVR Storage, Cache & Timeshift',
security: 'DRM & Stream Access ACL',
system: 'RTMP Watchdog & NGINX Logs',
relay: 'RTMP Relay (Pull & Push)',
account: 'Account'
};
document.getElementById('page-title').textContent = titles[name] || 'Control Plane';
}
function syncTabFromHash() {
const raw = (window.location.hash || '').replace(/^#\/?/, '').split(/[/?]/)[0];
const valid = ['streams', 'dvr', 'security', 'system', 'relay', 'account'];
const tab = valid.includes(raw) ? raw : 'streams';
if (!window.location.hash || window.location.hash === '#' || window.location.hash === '#/') {
window.history.replaceState(null, '', `#/${tab}`);
}
switchTab(tab, null, true);
}
window.addEventListener('hashchange', syncTabFromHash);
function connectSse() {
const es = new EventSource('/api/v1/stats/sse');
es.onopen = () => {
document.getElementById('sse-badge').textContent = 'SSE: LIVE';
document.getElementById('sse-badge').className = 'badge ok';
};
es.onerror = () => {
document.getElementById('sse-badge').textContent = 'SSE: RECONNECTING';
document.getElementById('sse-badge').className = 'badge warn';
};
es.onmessage = (ev) => {
try { renderStats(JSON.parse(ev.data)); } catch (_) {}
};
}
function renderStats(d) {
const inMbps = ((d.ingress_bps || 0) / 1e6).toFixed(2);
const outMbps = ((d.egress_bps || 0) / 1e6).toFixed(2);
document.getElementById('kpi-in').textContent = `${inMbps} Mbps`;
document.getElementById('kpi-out').textContent = `${outMbps} Mbps`;
document.getElementById('kpi-pubs').textContent = `${d.active_publishers || 0} active publishers`;
document.getElementById('kpi-viewers').textContent = `${d.viewers_flv || 0} FLV / ${d.viewers_hls || 0} HLS viewers`;
document.getElementById('kpi-ram').textContent = `${((d.ram_bytes || 0) / 1048576).toFixed(2)} MB`;
document.getElementById('kpi-uptime').textContent = `${d.uptime_sec || 0}s`;
document.getElementById('kpi-pid').textContent = `Master PID: ${d.master_pid || 'standalone'}`;
document.getElementById('sb-pid').textContent = `PID: ${d.master_pid || 'standalone'}`;
document.getElementById('sb-uptime').textContent = `UP: ${d.uptime_sec || 0}s`;
historyIn.push(parseFloat(inMbps)); historyIn.shift();
historyOut.push(parseFloat(outMbps)); historyOut.shift();
drawSparkline('line-in', historyIn);
drawSparkline('line-out', historyOut);
if (Array.isArray(d.streams)) {
latestStreams = d.streams;
document.getElementById('nav-stream-count').textContent = d.streams.length;
renderStreamsTable(d.streams);
}
}
function drawSparkline(id, arr) {
const max = Math.max(1, ...historyIn, ...historyOut);
const pts = arr.map((v, i) => {
const x = (i / (arr.length - 1)) * 600;
const y = 96 - (v / max) * 88;
return `${x.toFixed(1)},${y.toFixed(1)}`;
}).join(' ');
document.getElementById(id).setAttribute('points', pts);
}
function renderStreamsTable(streams) {
const tbody = document.getElementById('streams-tbody');
const sel = document.getElementById('dvr-stream-select');
const prevSel = sel.value;
if (!streams.length) {
tbody.innerHTML = '<tr><td colspan="9" style="color:var(--muted); text-align:center; padding:24px;">Waiting for active RTMP/E-RTMP publishers...</td></tr>';
return;
}
sel.innerHTML = streams.map(s => `<option value="${s.app}/${s.stream}">${s.app}/${s.stream} (${s.dvr_segments} DVR segs)</option>`).join('');
if (prevSel) sel.value = prevSel;
syncDvrBounds();
tbody.innerHTML = streams.map(s => {
const gopOk = s.gop_interval_ms <= 4500;
const gopBadge = gopOk
? `<span class="badge ok">${(s.gop_interval_ms/1000).toFixed(2)}s</span>`
: `<span class="badge warn">${(s.gop_interval_ms/1000).toFixed(2)}s</span>`;
const base = s.stream.replace(/_(1080p|720p|480p|360p|240p|source|4k|uhd|fhd|hd|sd|high|mid|low|orig)$/i, '');
return `<tr>
<td><span class="status-dot"></span><strong>${s.app}/${s.stream}</strong></td>
<td>${s.video_codec} / ${s.audio_codec}</td>
<td>${s.width && s.height ? `${s.width}x${s.height}` : '--'} @ ${s.fps ? s.fps.toFixed(1).replace(/\.0$/, '') : '--'}</td>
<td>${s.bitrate_kbps} kbps</td>
<td>${gopBadge}</td>
<td>${s.bframe_delay_ms} ms (${s.bframes_detected} B)</td>
<td>${s.dvr_segments}</td>
<td>${s.viewers_flv} FLV / ${s.viewers_hls} HLS</td>
<td style="display:flex; gap:4px; flex-wrap:wrap;">
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${s.stream}.flv')"><i class="fa-regular fa-copy"></i> FLV</button>
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${s.stream}/index.m3u8')"><i class="fa-regular fa-copy"></i> HLS</button>
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${s.stream}/playlist.m3u8')"><i class="fa-regular fa-copy"></i> fMP4</button>
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${s.stream}/master_ll.m3u8')"><i class="fa-regular fa-copy"></i> LL-HLS</button>
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${s.stream}/manifest.mpd')"><i class="fa-regular fa-copy"></i> DASH</button>
<button class="btn sm" onclick="copyText(location.origin + '/${s.app}/${base}/master.m3u8')"><i class="fa-regular fa-copy"></i> ABR</button>
<button class="btn sm danger" onclick="kickStream('${s.app}/${s.stream}')"><i class="fa-solid fa-ban"></i> Kick</button>
</td>
</tr>`;
}).join('');
}
function fmtEpoch(sec) {
if (!sec) return '--';
return new Date(sec * 1000).toLocaleTimeString();
}
function syncDvrBounds() {
const val = document.getElementById('dvr-stream-select').value;
const s = latestStreams.find(x => `${x.app}/${x.stream}` === val);
if (!s || !s.dvr_start_epoch || !s.dvr_end_epoch) return;
const startSlider = document.getElementById('dvr-start-slider');
const stopSlider = document.getElementById('dvr-stop-slider');
startSlider.min = s.dvr_start_epoch; startSlider.max = s.dvr_end_epoch;
stopSlider.min = s.dvr_start_epoch; stopSlider.max = s.dvr_end_epoch;
if (parseInt(startSlider.value) < s.dvr_start_epoch) startSlider.value = s.dvr_start_epoch;
if (parseInt(stopSlider.value) > s.dvr_end_epoch || parseInt(stopSlider.value) <= 100) stopSlider.value = s.dvr_end_epoch;
updateDvrPreview();
}
function updateDvrPreview() {
const val = document.getElementById('dvr-stream-select').value;
if (!val) return;
const a = parseInt(document.getElementById('dvr-start-slider').value);
const b = parseInt(document.getElementById('dvr-stop-slider').value);
const start = Math.min(a, b);
const stop = Math.max(a, b);
document.getElementById('dvr-start-label').textContent = `${start} (${fmtEpoch(start)})`;
document.getElementById('dvr-stop-label').textContent = `${stop} (${fmtEpoch(stop)})`;
document.getElementById('dvr-url').value = `/dvr/${val}/index_${start}_${stop}.m3u8`;
}
async function previewDvrPlaylist() {
const url = document.getElementById('dvr-url').value;
if (!url) return;
const res = await fetch(url);
document.getElementById('dvr-preview').textContent = await res.text();
}
async function kickStream(stream) {
await fetch('/api/v1/streams/kick', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ stream })
});
showToast('Kicked publisher: ' + stream);
refreshStreams();
}
async function refreshStreams() {
const res = await fetch('/api/v1/streams');
if (!res.ok) return;
const data = await res.json();
latestStreams = data.streams || [];
document.getElementById('nav-stream-count').textContent = latestStreams.length;
renderStreamsTable(latestStreams);
}
async function loadDvrConfig() {
try {
const res = await fetch('/api/v1/dvr/config');
if (!res.ok) return;
const d = await res.json();
document.getElementById('dvr-enabled').checked = d.enabled !== false;
document.getElementById('dvr-primary-dir').value = d.primary_dir || '';
document.getElementById('dvr-backup-dir').value = d.backup_dir || '';
document.getElementById('dvr-cache-dir').value = d.cache_dir || '';
document.getElementById('dvr-cache-mb').value = d.cache_max_mb || 256;
document.getElementById('dvr-retention').value = d.retention_hours || 72;
document.getElementById('dvr-maxgb').value = d.max_disk_gb || 100;
document.getElementById('dvr-timeshift-gops').value = d.timeshift_window_gops || 8;
document.getElementById('nav-dvr-badge').textContent = d.enabled !== false ? 'ON' : 'OFF';
} catch (_) {}
}
async function saveDvrConfig() {
const body = {
enabled: document.getElementById('dvr-enabled').checked,
primary_dir: document.getElementById('dvr-primary-dir').value.trim() || null,
backup_dir: document.getElementById('dvr-backup-dir').value.trim() || null,
cache_dir: document.getElementById('dvr-cache-dir').value.trim() || null,
cache_max_mb: parseInt(document.getElementById('dvr-cache-mb').value) || 256,
retention_hours: parseInt(document.getElementById('dvr-retention').value) || 72,
max_disk_gb: parseFloat(document.getElementById('dvr-maxgb').value) || 100,
timeshift_window_gops: parseInt(document.getElementById('dvr-timeshift-gops').value) || 8
};
const res = await fetch('/api/v1/dvr/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(body)
});
if (res.ok) {
showToast('DVR storage & backup settings saved');
loadDvrConfig();
} else {
showToast('Failed to save DVR settings');
}
}
async function loadTokenConfig() {
try {
const res = await fetch('/api/v1/token/config');
if (!res.ok) return;
const d = await res.json();
document.getElementById('tok-enabled').checked = !!d.enabled;
document.getElementById('tok-secret').value = d.secret_key || '';
document.getElementById('tok-lock-fmt').checked = d.lock_format !== false;
document.getElementById('tok-bind-ip').checked = !!d.bind_ip;
} catch (_) {}
}
async function saveTokenConfig() {
const body = {
enabled: document.getElementById('tok-enabled').checked,
secret_key: document.getElementById('tok-secret').value.trim(),
lock_format: document.getElementById('tok-lock-fmt').checked,
bind_ip: document.getElementById('tok-bind-ip').checked
};
const res = await fetch('/api/v1/token/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(body)
});
if (res.ok) {
showToast('Play token policy saved');
loadTokenConfig();
} else {
showToast('Failed to save token policy');
}
}
async function signTestToken() {
const res = await fetch('/api/v1/token/sign', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({
app: document.getElementById('tok-gen-app').value.trim() || 'live',
stream: document.getElementById('tok-gen-stream').value.trim() || 'stream1',
format: document.getElementById('tok-gen-fmt').value,
ttl_sec: parseInt(document.getElementById('tok-gen-ttl').value) || 3600
})
});
if (!res.ok) return;
const d = await res.json();
document.getElementById('tok-out-query').value = d.query_url;
document.getElementById('tok-out-path').value = d.path_url;
document.getElementById('tok-gen-out').style.display = 'flex';
}
async function loadCorsConfig() {
try {
const res = await fetch('/api/v1/cors/config');
if (!res.ok) return;
const d = await res.json();
document.getElementById('cors-origins').value = d.allowed_origins || '';
} catch (_) {}
}
async function saveCorsConfig() {
const allowed_origins = document.getElementById('cors-origins').value.trim();
const res = await fetch('/api/v1/cors/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ allowed_origins })
});
if (res.ok) showToast(allowed_origins ? 'CORS restricted to: ' + allowed_origins : 'CORS set to wildcard (*)');
else showToast('Failed to save CORS settings');
}
async function loadHlsConfig() {
try {
const res = await fetch('/api/v1/hls/config');
if (!res.ok) return;
const d = await res.json();
document.getElementById('hls-time-naming').checked = d.time_based_naming !== false;
document.getElementById('hls-seg-ms').value = d.target_segment_ms || 4000;
document.getElementById('hls-part-ms').value = d.part_target_ms || 333;
document.getElementById('hls-window').value = d.window_size || 6;
} catch (_) {}
}
async function saveHlsConfig() {
const body = {
time_based_naming: document.getElementById('hls-time-naming').checked,
target_segment_ms: parseInt(document.getElementById('hls-seg-ms').value) || 4000,
part_target_ms: parseInt(document.getElementById('hls-part-ms').value) || 333,
window_size: parseInt(document.getElementById('hls-window').value) || 6
};
const res = await fetch('/api/v1/hls/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(body)
});
if (res.ok) showToast('HLS/DASH segment settings saved');
else showToast('Failed to save HLS settings');
}
async function loadRtmpConfig() {
try {
const res = await fetch('/api/v1/rtmp/config');
if (!res.ok) return;
const d = await res.json();
document.getElementById('rtmp-connect-ms').value = d.connect_timeout_ms || 10000;
document.getElementById('rtmp-idle-ms').value = d.idle_timeout_ms || 15000;
} catch (_) {}
}
async function saveRtmpConfig() {
const body = {
connect_timeout_ms: parseInt(document.getElementById('rtmp-connect-ms').value) || 10000,
idle_timeout_ms: parseInt(document.getElementById('rtmp-idle-ms').value) || 15000
};
const res = await fetch('/api/v1/rtmp/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(body)
});
if (res.ok) showToast('RTMP Watchdog timeouts updated');
}
async function loadAcl() {
try {
const res = await fetch('/api/v1/acl');
if (!res.ok) return;
const list = await res.json();
const tbody = document.getElementById('acl-tbody');
if (!list.length) {
tbody.innerHTML = '<tr><td colspan="4" style="color:var(--muted); text-align:center;">No ACL rules configured</td></tr>';
return;
}
tbody.innerHTML = list.map(a => `<tr>
<td>${a.stream}</td>
<td>${a.token || '--'}</td>
<td>${a.allow_publish ? 'ALLOW' : 'DENY'}</td>
<td>${a.allow_play ? 'ALLOW' : 'DENY'}</td>
</tr>`).join('');
} catch (_) {}
}
async function saveAcl() {
const key = document.getElementById('acl-key').value.trim();
const token = document.getElementById('acl-token').value.trim();
if (!key) return;
await fetch('/api/v1/acl', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ stream: key, token, allow_publish: true, allow_play: true })
});
showToast('ACL updated for ' + key);
loadAcl();
}
async function checkForUpdates(manual) {
try {
const res = await fetch('/api/v1/system/update/check');
if (!res.ok) return;
const d = await res.json();
if (d.ota_disabled) {
const card = document.getElementById('ota-card');
if (card) card.style.display = 'none';
const pill = document.getElementById('nav-update-pill');
if (pill) pill.style.display = 'none';
const banner = document.getElementById('update-banner');
if (banner) banner.style.display = 'none';
return;
}
document.getElementById('sb-ver').textContent = 'VER: v' + (d.current_version || '--');
const badge = document.getElementById('upd-badge');
const btn = document.getElementById('upd-apply-btn');
const pill = document.getElementById('nav-update-pill');
const banner = document.getElementById('update-banner');
const box = document.getElementById('upd-changelog');
if (d.update_available) {
badge.textContent = 'NEW: v' + d.latest_version;
badge.className = 'badge warn';
btn.style.display = 'inline-block';
pill.style.display = 'inline-block';
banner.style.display = 'inline-block';
banner.innerHTML = '<i class="fa-solid fa-cloud-arrow-down"></i> Update v' + d.latest_version;
box.textContent = 'Current: v' + d.current_version + ' -> Latest: v' + d.latest_version + '\n' + (d.release_url ? d.release_url + '\n\n' : '\n') + (d.changelog || '');
if (manual) showToast('Update available: v' + d.latest_version);
} else if (d.error) {
badge.textContent = 'v' + (d.current_version || '--');
badge.className = 'badge';
if (manual) box.textContent = 'Update check error: ' + d.error;
} else {
badge.textContent = 'UP TO DATE (v' + (d.latest_version || d.current_version) + ')';
badge.className = 'badge ok';
btn.style.display = 'none';
pill.style.display = 'none';
banner.style.display = 'none';
box.textContent = 'Up to date (v' + (d.current_version || '--') + ')\n\n' + (d.changelog || '');
if (manual) showToast('Already on latest version');
}
} catch (_) {}
}
async function applyOtaUpdate() {
if (!confirm('Pull latest code from GitHub, compile release binary, and restart nginx-rtmp?')) return;
const btn = document.getElementById('upd-apply-btn');
const box = document.getElementById('upd-changelog');
btn.disabled = true;
box.textContent = 'Starting OTA update...\n';
await fetch('/api/v1/system/update/apply', { method: 'POST' });
const timer = setInterval(async () => {
try {
const r = await _fetch('/api/v1/system/update/status');
if (!r.ok) return;
const st = await r.json();
if (st.log) box.textContent = st.log;
if (st.status === 'done') {
clearInterval(timer);
showToast('Update complete! Reloading...');
setTimeout(() => location.reload(), 4000);
} else if (st.status === 'error') {
clearInterval(timer);
btn.disabled = false;
showToast('OTA update failed — check log');
}
} catch (_) {
clearInterval(timer);
box.textContent += '\nService restarting... reloading in 5s';
setTimeout(() => location.reload(), 5000);
}
}, 2000);
}
async function nginxAction(action) {
const res = await fetch(`/api/v1/nginx/${action}`, { method: 'POST' });
const txt = await res.text();
const box = document.getElementById('nginx-logs');
box.textContent = `[${action}] ${txt}\n` + box.textContent;
showToast(`NGINX ${action} executed`);
}
async function loadLogs() {
try {
const res = await fetch('/api/v1/nginx/logs');
if (res.ok) document.getElementById('nginx-logs').textContent = await res.text();
} catch (_) {}
}
function copyText(t) {
if (navigator.clipboard) navigator.clipboard.writeText(t);
showToast('Copied: ' + t);
}
async function checkInitialSetup() {
try {
const res = await fetch('/api/v1/setup/status');
const data = await res.json();
if (!data.initialized) {
document.getElementById('setup-modal').classList.add('open');
}
} catch (_) {}
}
async function submitInitialSetup() {
const username = document.getElementById('setup-user').value.trim();
const password = document.getElementById('setup-pass').value;
const confirm = document.getElementById('setup-pass2').value;
const errEl = document.getElementById('setup-err');
if (!username || password.length < 4) {
errEl.textContent = 'Username required and password must be >= 4 chars.';
return;
}
if (password !== confirm) {
errEl.textContent = 'Passwords do not match.';
return;
}
const res = await fetch('/api/v1/setup', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ username, password })
});
if (res.ok) {
document.getElementById('setup-modal').classList.remove('open');
location.reload();
} else {
const d = await res.json().catch(() => ({}));
errEl.textContent = d.error || 'Setup failed';
}
}
async function loadDrmConfig() {
try {
const res = await fetch('/api/v1/drm');
if (!res.ok) return;
const d = await res.json();
document.getElementById('drm-enabled').checked = !!d.enabled;
document.getElementById('drm-clearkey').checked = !!d.clearkey_enabled;
document.getElementById('drm-frags').value = d.frags_per_key || 5;
document.getElementById('drm-ttl').value = d.key_ttl_ms || 1500;
document.getElementById('drm-storage').value = d.storage_mode || 'RamOnly';
document.getElementById('drm-sign').checked = !!d.sign_key_uri;
document.getElementById('drm-status').textContent =
(d.enabled ? 'HLS:AES ' : 'HLS:CLR ') + (d.clearkey_enabled ? 'DASH:CENC' : 'DASH:CLR');
} catch (_) {}
}
async function saveDrmConfig() {
const body = {
enabled: document.getElementById('drm-enabled').checked,
clearkey_enabled: document.getElementById('drm-clearkey').checked,
frags_per_key: parseInt(document.getElementById('drm-frags').value) || 5,
key_ttl_ms: parseInt(document.getElementById('drm-ttl').value) || 1500,
storage_mode: document.getElementById('drm-storage').value,
sign_key_uri: document.getElementById('drm-sign').checked
};
await fetch('/api/v1/drm', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(body)
});
showToast('DRM configuration applied');
loadDrmConfig();
}
let _appsCfg={strict_allowlist:false,apps:[]};
function _parseOptBool(v){return v==='true'?true:(v==='false'?false:null);}
function _fmtOptBool(v){return v===true?'<span class="badge ok">ON</span>':(v===false?'<span class="badge">OFF</span>':'<span style="color:var(--muted)">Inherit</span>');}
async function loadAppsConfig(){try{const res=await fetch('/api/v1/apps');if(!res.ok)return;_appsCfg=await res.json();document.getElementById('apps-strict').checked=!!_appsCfg.strict_allowlist;renderAppsTable();}catch(_){}}
function renderAppsTable(){const tb=document.getElementById('apps-tbody');const list=_appsCfg.apps||[];if(!list.length){tb.innerHTML='<tr><td colspan="6" style="color:var(--muted);text-align:center;">All apps inherit global defaults</td></tr>';return;}tb.innerHTML=list.map((a,idx)=>`<tr><td><b>${escapeHtml(a.name)}</b></td><td>${_fmtOptBool(a.dvr_enabled)}</td><td>${_fmtOptBool(a.drm_enabled)}</td><td>${escapeHtml((a.allow_publish_ips||[]).join(', ')||'Any')}</td><td>${escapeHtml(a.publish_token||'-')}</td><td><button class="btn danger" style="padding:4px 8px;" onclick="deleteApp(${idx})"><i class="fa-solid fa-trash"></i></button></td></tr>`).join('');}
async function saveAppsConfig(){_appsCfg.strict_allowlist=document.getElementById('apps-strict').checked;await fetch('/api/v1/apps',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(_appsCfg)});showToast('Application blocks saved');renderAppsTable();}
async function addOrUpdateApp(){const name=document.getElementById('app-name').value.trim().replace(/^\/+|\/+$/g,'');if(!name)return showToast('Enter an app name');const ips=document.getElementById('app-ips').value.split(',').map(s=>s.trim()).filter(Boolean);const tok=document.getElementById('app-tok').value.trim()||null;const item={name,dvr_enabled:_parseOptBool(document.getElementById('app-dvr').value),drm_enabled:_parseOptBool(document.getElementById('app-drm').value),clearkey_enabled:null,allow_publish_ips:ips,publish_token:tok};const list=_appsCfg.apps||[];const idx=list.findIndex(x=>x.name===name);if(idx>=0)list[idx]=item;else list.push(item);_appsCfg.apps=list;await saveAppsConfig();}
async function deleteApp(idx){_appsCfg.apps.splice(idx,1);await saveAppsConfig();}
async function rotateDrmKey() {
await fetch('/api/v1/drm/rotate', { method: 'POST' });
document.getElementById('drm-status').textContent = 'DRM: KEY ROTATED';
showToast('Rotated encryption keys');
}
async function saveAccount() {
const err = document.getElementById('acc-err');
err.textContent = '';
const res = await fetch('/api/v1/account', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({
current_username: document.getElementById('acc-cur-user').value.trim(),
current_password: document.getElementById('acc-cur-pass').value,
new_username: document.getElementById('acc-new-user').value.trim(),
new_password: document.getElementById('acc-new-pass').value
})
});
if (res.ok) {
showToast('Account updated - please sign in again');
setTimeout(logout, 1200);
} else {
const d = await res.json().catch(() => ({}));
err.textContent = d.error || 'Failed to update account';
}
}
async function logout() {
try { await fetch('/api/v1/logout', { method: 'POST' }); } catch (_) {}
location.reload();
}
function showLogin() {
document.body.classList.add('locked');
document.getElementById('login-modal').classList.add('open');
setTimeout(() => document.getElementById('login-user').focus(), 50);
}
function toggleLoginPw() {
const p = document.getElementById('login-pass');
const show = p.type === 'password';
p.type = show ? 'text' : 'password';
document.getElementById('login-eye').className = show ? 'fa-solid fa-eye-slash' : 'fa-solid fa-eye';
}
async function doLogin(e) {
e.preventDefault();
const btn = document.getElementById('login-btn');
const err = document.getElementById('login-err');
err.textContent = '';
btn.disabled = true;
btn.innerHTML = '<i class="fa-solid fa-spinner fa-spin"></i> Signing in...';
try {
const res = await fetch('/api/v1/login', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ username: document.getElementById('login-user').value, password: document.getElementById('login-pass').value })
});
if (res.ok) { location.reload(); return false; }
const d = await res.json().catch(() => ({}));
err.textContent = d.error || 'Login failed';
} catch (_) { err.textContent = 'Network error'; }
btn.disabled = false;
btn.innerHTML = '<i class="fa-solid fa-right-to-bracket"></i> Sign in';
return false;
}
const _fetch = window.fetch.bind(window);
window.fetch = async (...a) => {
const r = await _fetch(...a);
if (r.status === 401 && !String(a[0]).includes('/api/v1/login')) showLogin();
return r;
};
async function boot() {
try {
const st = await (await _fetch('/api/v1/setup/status')).json();
if (!st.initialized) { document.body.classList.add('locked'); document.getElementById('setup-modal').classList.add('open'); return; }
const s = await _fetch('/api/v1/session');
if (!s.ok) { showLogin(); return; }
} catch (_) { showLogin(); return; }
document.body.classList.remove('locked');
syncTabFromHash();
loadDrmConfig();
loadDvrConfig();
loadHlsConfig();
loadCorsConfig();
loadTokenConfig();
loadRtmpConfig();
loadAcl();
loadAppsConfig();
loadRelayConfig();
loadRelayStatus();
checkForUpdates(false);
connectSse();
loadLogs();
setInterval(loadLogs, 5000);
setInterval(loadRelayStatus, 4000);
}
boot();
let relayConfig = { pulls: [], pushes: [] };
let relayStatuses = [];
function fmtBytes(b) {
if (!b) return '0 B';
if (b < 1024) return `${b} B`;
if (b < 1048576) return `${(b / 1024).toFixed(1)} KB`;
if (b < 1073741824) return `${(b / 1048576).toFixed(2)} MB`;
return `${(b / 1073741824).toFixed(2)} GB`;
}
async function loadRelayConfig() {
try {
const r = await fetch('/api/v1/relay/config');
if (r.ok) {
relayConfig = await r.json();
renderRelayTables();
}
} catch (_) {}
}
async function loadRelayStatus() {
try {
const r = await fetch('/api/v1/relay/status');
if (r.ok) {
relayStatuses = await r.json();
renderRelayTables();
}
} catch (_) {}
}
async function saveRelayConfig() {
const r = await fetch('/api/v1/relay/config', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify(relayConfig)
});
if (r.ok) {
showToast('Relay configuration saved');
renderRelayTables();
setTimeout(loadRelayStatus, 800);
} else {
showToast('Failed to save relay configuration');
}
}
function addPullRule() {
const app = (document.getElementById('pull-app').value || '').trim();
const stream = (document.getElementById('pull-stream').value || '').trim();
const source_url = (document.getElementById('pull-url').value || '').trim();
const reconnect_ms = parseInt(document.getElementById('pull-reconnect').value || '3000', 10);
if (!app || !stream || !(source_url.startsWith('rtmp://') || source_url.startsWith('rtmps://'))) {
showToast('Enter app, stream, and valid rtmp:// or rtmps:// source URL');
return;
}
relayConfig.pulls.push({
id: 'pull_' + Date.now(),
enabled: true,
app,
stream,
source_url,
reconnect_ms: isNaN(reconnect_ms) ? 3000 : reconnect_ms
});
document.getElementById('pull-stream').value = '';
document.getElementById('pull-url').value = '';
saveRelayConfig();
}
function addPushRule() {
const app = (document.getElementById('push-app').value || '').trim();
const stream = (document.getElementById('push-stream').value || '').trim();
const target_url = (document.getElementById('push-url').value || '').trim();
const reconnect_ms = parseInt(document.getElementById('push-reconnect').value || '3000', 10);
if (!app || !stream || !(target_url.startsWith('rtmp://') || target_url.startsWith('rtmps://'))) {
showToast('Enter app, stream (or *), and valid rtmp:// or rtmps:// target URL');
return;
}
relayConfig.pushes.push({
id: 'push_' + Date.now(),
enabled: true,
app,
stream,
target_url,
reconnect_ms: isNaN(reconnect_ms) ? 3000 : reconnect_ms
});
document.getElementById('push-stream').value = '';
document.getElementById('push-url').value = '';
saveRelayConfig();
}
function toggleRelayRule(kind, id) {
const arr = kind === 'pull' ? relayConfig.pulls : relayConfig.pushes;
const item = arr.find(x => x.id === id);
if (item) {
item.enabled = !item.enabled;
saveRelayConfig();
}
}
function deleteRelayRule(kind, id) {
if (kind === 'pull') relayConfig.pulls = relayConfig.pulls.filter(x => x.id !== id);
else relayConfig.pushes = relayConfig.pushes.filter(x => x.id !== id);
saveRelayConfig();
}
function relayStatusBadge(enabled, statuses) {
if (!enabled) return '<span class="badge">DISABLED</span>';
if (!statuses.length) return '<span class="badge">IDLE</span>';
const st = statuses[0];
if (st.state === 'connected') return '<span class="badge ok">CONNECTED</span>';
if (st.state === 'connecting') return '<span class="badge warn">CONNECTING</span>';
return `<span class="badge err" title="${(st.last_error || '').replace(/"/g, '&quot;')}">ERROR</span>`;
}
function renderRelayTables() {
const countEl = document.getElementById('nav-relay-count');
if (countEl) countEl.textContent = String((relayConfig.pulls?.length || 0) + (relayConfig.pushes?.length || 0));
const pullBody = document.getElementById('relay-pull-body');
if (pullBody) {
if (!relayConfig.pulls || !relayConfig.pulls.length) {
pullBody.innerHTML = '<tr><td colspan="6" style="text-align:center; color:var(--muted);">No RTMP pull rules configured</td></tr>';
} else {
pullBody.innerHTML = relayConfig.pulls.map(r => {
const sts = relayStatuses.filter(s => s.kind === 'pull' && s.id === r.id);
const bytes = sts.reduce((acc, s) => acc + (s.bytes_transferred || 0), 0);
return `<tr>
<td><code>/${r.app}/${r.stream}</code></td>
<td><code>${r.source_url}</code></td>
<td>${r.reconnect_ms} ms</td>
<td>${relayStatusBadge(r.enabled, sts)}</td>
<td>${fmtBytes(bytes)}</td>
<td style="display:flex; gap:6px;">
<button class="btn" onclick="toggleRelayRule('pull','${r.id}')">${r.enabled ? 'Disable' : 'Enable'}</button>
<button class="btn danger" onclick="deleteRelayRule('pull','${r.id}')"><i class="fa-solid fa-trash"></i></button>
</td>
</tr>`;
}).join('');
}
}
const pushBody = document.getElementById('relay-push-body');
if (pushBody) {
if (!relayConfig.pushes || !relayConfig.pushes.length) {
pushBody.innerHTML = '<tr><td colspan="6" style="text-align:center; color:var(--muted);">No RTMP push rules configured</td></tr>';
} else {
pushBody.innerHTML = relayConfig.pushes.map(r => {
const sts = relayStatuses.filter(s => s.kind === 'push' && s.id === r.id);
const bytes = sts.reduce((acc, s) => acc + (s.bytes_transferred || 0), 0);
return `<tr>
<td><code>/${r.app}/${r.stream}</code></td>
<td><code>${r.target_url}</code></td>
<td>${r.reconnect_ms} ms</td>
<td>${relayStatusBadge(r.enabled, sts)}</td>
<td>${fmtBytes(bytes)}</td>
<td style="display:flex; gap:6px;">
<button class="btn" onclick="toggleRelayRule('push','${r.id}')">${r.enabled ? 'Disable' : 'Enable'}</button>
<button class="btn danger" onclick="deleteRelayRule('push','${r.id}')"><i class="fa-solid fa-trash"></i></button>
</td>
</tr>`;
}).join('');
}
}
}
function openPurgeModal() {
const sel = document.getElementById('purge-target');
sel.innerHTML = '<option value="all">All Streams (Delete Everything)</option>';
(latestStreams || []).forEach(s => {
const key = `${s.app}/${s.stream}`;
const opt = document.createElement('option');
opt.value = key;
opt.textContent = `${key} (${s.dvr_segments || 0} DVR segs)`;
sel.appendChild(opt);
});
document.getElementById('purge-modal').classList.add('open');
}
function closePurgeModal() {
document.getElementById('purge-modal').classList.remove('open');
}
async function confirmPurgeDvr() {
const target = document.getElementById('purge-target').value || 'all';
const r = await fetch('/api/v1/dvr/purge', {
method: 'POST',
headers: { 'Content-Type': 'application/json' },
body: JSON.stringify({ target })
});
closePurgeModal();
if (r.ok) {
showToast(`Purged DVR files (${target})`);
} else {
showToast('Failed to purge DVR files');
}
}