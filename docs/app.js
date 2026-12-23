const LS_NODES = 'freestream_nodes_v1';
const LS_PROGRESS = 'freestream_progress_v1';
const LS_WATCHLIST = 'freestream_watchlist_v1';

const state = {
  configuredNodes: [],
  nodeStatuses: [],
  activeNode: null,
  videos: [],
  activeVideo: null,
  activeLang: 'ALL',
  search: '',
  hls: null,
  failoverTried: new Set(),
};

const els = {
  video: document.getElementById('video'),
  title: document.getElementById('movieTitle'),
  meta: document.getElementById('movieMeta'),
  banner: document.getElementById('statusBanner'),
  streamInfo: document.getElementById('streamInfo'),
  quality: document.getElementById('qualitySelect'),
  audio: document.getElementById('audioSelect'),
  sub: document.getElementById('subSelect'),
  speed: document.getElementById('speedSelect'),
  search: document.getElementById('searchInput'),
  langFilters: document.getElementById('langFilters'),
  grid: document.getElementById('libraryGrid'),
  nodePill: document.getElementById('nodePill'),
  nodeDialog: document.getElementById('nodeDialog'),
  nodesTextarea: document.getElementById('nodesTextarea'),
  nodeStatusList: document.getElementById('nodeStatusList'),
  saveNodesBtn: document.getElementById('saveNodesBtn'),
  watchToggle: document.getElementById('watchToggle'),
};

function readJson(key, fallback) {
  try {
    return JSON.parse(localStorage.getItem(key) || '') || fallback;
  } catch {
    return fallback;
  }
}

function showBanner(msg) {
  els.banner.textContent = msg || '';
  els.banner.style.display = msg ? 'block' : 'none';
}

function fmtDuration(sec) {
  const s = Math.floor(sec || 0);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s % 60;
  return h > 0 ? `${h}h ${m}m` : `${m}:${String(r).padStart(2, '0')}`;
}

async function loadConfiguredNodes() {
  const params = new URLSearchParams(location.search);
  const qp = params.get('nodes');
  if (qp) {
    return qp.split(',').map(s => s.trim().replace(/\/+$/, '')).filter(Boolean);
  }
  const saved = readJson(LS_NODES, null);
  if (Array.isArray(saved) && saved.length) {
    return saved;
  }
  try {
    const res = await fetch('./nodes.json', { cache: 'no-store' });
    const data = await res.json();
    return (data.nodes || []).map(s => s.trim().replace(/\/+$/, '')).filter(Boolean);
  } catch {
    return ['http://127.0.0.1:8080'];
  }
}

async function pingNode(url) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 3500);
  const t0 = performance.now();
  try {
    const res = await fetch(`${url}/api/health`, { signal: ctrl.signal, cache: 'no-store' });
    clearTimeout(timer);
    if (!res.ok) return { url, online: false, ms: null };
    const data = await res.json();
    return {
      url,
      online: true,
      ms: Math.round(performance.now() - t0),
      nodeId: data.node_id || 'node',
      videos: data.videos ?? 0,
    };
  } catch {
    clearTimeout(timer);
    return { url, online: false, ms: null };
  }
}

async function discoverNodes() {
  const results = await Promise.all(state.configuredNodes.map(pingNode));
  state.nodeStatuses = results;
  const online = results.filter(r => r.online).sort((a, b) => a.ms - b.ms);
  const dotCls = online.length ? 'online' : 'offline';
  const label = online.length
    ? `${online.length}/${results.length} online · ${online[0].ms}ms`
    : `0/${results.length} online`;
  els.nodePill.innerHTML = `<span class="dot ${dotCls}"></span><span>${label}</span>`;

  els.nodeStatusList.innerHTML = results.map(r => (
    `<div class="node-row"><span><span class="dot ${r.online ? 'online' : 'offline'}"></span> ${r.url}</span><span class="muted">${r.online ? `${r.nodeId} · ${r.ms}ms · ${r.videos} movies` : 'offline'}</span></div>`
  )).join('');

  return online;
}

async function fetchLibrary(nodeUrl) {
  const res = await fetch(`${nodeUrl}/api/videos`, { cache: 'no-store' });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return await res.json();
}

function renderFilters() {
  const langs = new Set(['ALL', 'WATCHLIST']);
  state.videos.forEach(v => (v.languages || []).forEach(l => langs.add(l.toUpperCase())));
  els.langFilters.innerHTML = '';
  langs.forEach(lang => {
    const btn = document.createElement('button');
    btn.className = `chip ${state.activeLang === lang ? 'active' : ''}`;
    btn.textContent = lang === 'WATCHLIST' ? 'Watchlist' : lang;
    btn.addEventListener('click', () => {
      state.activeLang = lang;
      renderFilters();
      renderGrid();
    });
    els.langFilters.appendChild(btn);
  });
}

function renderGrid() {
  const progress = readJson(LS_PROGRESS, {});
  const watchlist = new Set(readJson(LS_WATCHLIST, []));
  const q = state.search.trim().toLowerCase();

  const filtered = state.videos.filter(v => {
    if (q && !v.title.toLowerCase().includes(q) && !v.id.toLowerCase().includes(q)) return false;
    if (state.activeLang === 'WATCHLIST') return watchlist.has(v.id);
    if (state.activeLang !== 'ALL') {
      return (v.languages || []).map(l => l.toUpperCase()).includes(state.activeLang);
    }
    return true;
  });

  if (!filtered.length) {
    els.grid.innerHTML = '<div class="muted small">No movies match your filter.</div>';
    return;
  }

  els.grid.innerHTML = '';
  filtered.forEach(v => {
    const btn = document.createElement('button');
    btn.className = `card ${state.activeVideo && state.activeVideo.id === v.id ? 'active' : ''}`;
    const savedPos = progress[v.id] || 0;
    const pct = v.duration_secs > 0 ? Math.min(100, (savedPos / v.duration_secs) * 100) : 0;
    btn.innerHTML = `
      <div class="card-title">${v.title}</div>
      <div class="card-meta">${fmtDuration(v.duration_secs)} &middot; ${(v.qualities || []).join('/')} &middot; ${(v.languages || []).join(', ').toUpperCase()}</div>
      ${pct > 1 ? `<div class="progress-track"><div class="progress-fill" style="width:${pct.toFixed(1)}%"></div></div>` : ''}
    `;
    btn.addEventListener('click', () => playVideo(v, savedPos));
    els.grid.appendChild(btn);
  });
}

function updateWatchButton() {
  if (!state.activeVideo) return;
  const wl = new Set(readJson(LS_WATCHLIST, []));
  const saved = wl.has(state.activeVideo.id);
  els.watchToggle.textContent = saved ? 'In Watchlist' : '+ Watchlist';
}

function populateSelectors(hls) {
  els.quality.innerHTML = '<option value="-1">Auto</option>';
  hls.levels.forEach((lvl, i) => {
    const o = document.createElement('option');
    o.value = String(i);
    o.textContent = lvl.height ? `${lvl.height}p` : `Level ${i + 1}`;
    els.quality.appendChild(o);
  });

  els.audio.innerHTML = '';
  hls.audioTracks.forEach((tr, i) => {
    const o = document.createElement('option');
    o.value = String(i);
    o.textContent = `${tr.name || tr.lang}`;
    if (i === hls.audioTrack) o.selected = true;
    els.audio.appendChild(o);
  });

  els.sub.innerHTML = '<option value="-1">Off</option>';
  hls.subtitleTracks.forEach((tr, i) => {
    const o = document.createElement('option');
    o.value = String(i);
    o.textContent = `${tr.name || tr.lang}`;
    els.sub.appendChild(o);
  });
  els.sub.value = String(hls.subtitleTrack);
}

async function failoverToNextNode(resumeTime) {
  if (!state.activeVideo) return;
  state.failoverTried.add(state.activeNode);
  const online = await discoverNodes();
  const next = online.find(n => !state.failoverTried.has(n.url));
  if (!next) {
    showBanner('All phone nodes are offline or unreachable. Check Nodes settings.');
    return;
  }
  state.activeNode = next.url;
  showBanner(`Active node dropped — switched seamlessly to ${next.nodeId} (${next.ms}ms)!`);
  playVideo(state.activeVideo, resumeTime, true);
}

function playVideo(v, resumeSec = 0, isFailover = false) {
  if (!state.activeNode) return;
  if (!isFailover) {
    state.failoverTried.clear();
    showBanner('');
  }
  state.activeVideo = v;
  els.title.textContent = v.title;
  els.meta.textContent = `${fmtDuration(v.duration_secs)} · ${(v.qualities || []).join('/')} · Node: ${state.activeNode}`;
  updateWatchButton();
  renderGrid();

  const masterUrl = `${state.activeNode}${v.master_url}`;
  if (state.hls) {
    state.hls.destroy();
    state.hls = null;
  }

  if (window.Hls && Hls.isSupported()) {
    const hls = new Hls({ enableWorker: true, maxBufferLength: 30 });
    state.hls = hls;
    hls.loadSource(masterUrl);
    hls.attachMedia(els.video);

    hls.on(Hls.Events.MANIFEST_PARSED, () => {
      populateSelectors(hls);
      if (resumeSec > 2 && resumeSec < (v.duration_secs - 5)) {
        els.video.currentTime = resumeSec;
      }
      els.streamInfo.textContent = 'Ready';
    });
    hls.on(Hls.Events.FRAG_LOADED, (_, data) => {
      const kb = Math.round((data.frag.stats.loaded || 0) / 1024);
      els.streamInfo.textContent = `${data.frag.type.toUpperCase()} #${data.frag.sn} · ${kb} KB`;
    });
    hls.on(Hls.Events.ERROR, (_, data) => {
      if (data.fatal) {
        if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
          failoverToNextNode(els.video.currentTime || resumeSec);
        } else {
          showBanner(`Playback error: ${data.details}`);
        }
      }
    });
  } else if (els.video.canPlayType('application/vnd.apple.mpegurl')) {
    els.video.src = masterUrl;
    if (resumeSec > 2) els.video.currentTime = resumeSec;
  } else {
    showBanner('hls.js unavailable and browser does not support native HLS.');
  }
}

async function boot() {
  state.configuredNodes = await loadConfiguredNodes();
  els.nodesTextarea.value = state.configuredNodes.join('\n');
  const online = await discoverNodes();

  if (!online.length) {
    els.title.textContent = 'No online phone nodes';
    showBanner('Start a tg-hls-server node or click the node pill to update URLs.');
    return;
  }

  state.activeNode = online[0].url;
  try {
    state.videos = await fetchLibrary(state.activeNode);
    renderFilters();
    renderGrid();
    if (state.videos.length) {
      const progress = readJson(LS_PROGRESS, {});
      playVideo(state.videos[0], progress[state.videos[0].id] || 0);
    }
  } catch (err) {
    showBanner(`Failed to fetch catalog from ${state.activeNode}: ${err.message}`);
  }
}

els.quality.addEventListener('change', () => {
  if (state.hls) state.hls.currentLevel = Number(els.quality.value);
});
els.audio.addEventListener('change', () => {
  if (state.hls) state.hls.audioTrack = Number(els.audio.value);
});
els.sub.addEventListener('change', () => {
  if (state.hls) state.hls.subtitleTrack = Number(els.sub.value);
});
els.speed.addEventListener('change', () => {
  els.video.playbackRate = Number(els.speed.value);
});
els.search.addEventListener('input', () => {
  state.search = els.search.value;
  renderGrid();
});
els.watchToggle.addEventListener('click', () => {
  if (!state.activeVideo) return;
  const wl = new Set(readJson(LS_WATCHLIST, []));
  if (wl.has(state.activeVideo.id)) wl.delete(state.activeVideo.id);
  else wl.add(state.activeVideo.id);
  localStorage.setItem(LS_WATCHLIST, JSON.stringify([...wl]));
  updateWatchButton();
  renderGrid();
});
els.nodePill.addEventListener('click', async () => {
  await discoverNodes();
  els.nodeDialog.showModal();
});
els.saveNodesBtn.addEventListener('click', async () => {
  const list = els.nodesTextarea.value
    .split('\n')
    .map(s => s.trim().replace(/\/+$/, ''))
    .filter(Boolean);
  if (!list.length) return;
  localStorage.setItem(LS_NODES, JSON.stringify(list));
  els.nodeDialog.close();
  await boot();
});

els.video.addEventListener('timeupdate', () => {
  if (!state.activeVideo || !els.video.currentTime) return;
  const progress = readJson(LS_PROGRESS, {});
  progress[state.activeVideo.id] = els.video.currentTime;
  localStorage.setItem(LS_PROGRESS, JSON.stringify(progress));
});

document.addEventListener('keydown', (e) => {
  if (['INPUT', 'SELECT', 'TEXTAREA'].includes(document.activeElement.tagName)) return;
  if (e.code === 'Space' || e.key.toLowerCase() === 'k') {
    e.preventDefault();
    els.video.paused ? els.video.play() : els.video.pause();
  } else if (e.key === 'ArrowRight') {
    els.video.currentTime = Math.min(els.video.duration || Infinity, els.video.currentTime + 10);
  } else if (e.key === 'ArrowLeft') {
    els.video.currentTime = Math.max(0, els.video.currentTime - 10);
  } else if (e.key.toLowerCase() === 'm') {
    els.video.muted = !els.video.muted;
  } else if (e.key.toLowerCase() === 'f') {
    document.fullscreenElement ? document.exitFullscreen() : els.video.requestFullscreen();
  }
});

boot();
setInterval(discoverNodes, 30000);
