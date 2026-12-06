'use strict';

const grid = document.querySelector('#cameras');
const message = document.querySelector('#message');
const refresh = document.querySelector('#refresh');
let tiles = [];
let refreshGeneration = 0;
// A 'disconnected' WebRTC connection often recovers by itself.
const DISCONNECT_GRACE_MS = 5000;
// Restarts after the server ends a session: 1 s, 2 s, 4 s… up to 30 s, five times.
const MAX_RESTARTS = 5;
const MAX_RESTART_DELAY_MS = 30000;
// A session that played this long counts as healthy: restarts start over.
const STABLE_SESSION_MS = 30000;

async function request(url, options = {}) {
  const response = await fetch(url, { credentials: 'same-origin', ...options });
  if (!response.ok) {
    const contentType = response.headers.get('content-type') || '';
    const detail = contentType.includes('application/json') ? (await response.json().catch(() => ({}))).error : '';
    const error = new Error(`${response.status} ${response.statusText}${detail ? `: ${detail}` : ''}`);
    error.status = response.status;
    throw error;
  }
  if (response.status === 204) return null;
  const text = await response.text();
  return text ? JSON.parse(text) : null;
}

function jsonPost(url, body, keepalive = false) {
  return request(url, {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body), keepalive,
  });
}

function deleteSession(id, keepalive = false) {
  return request(`/api/session/${encodeURIComponent(id)}`, { method: 'DELETE', keepalive });
}

function sendHeartbeat(id) {
  return jsonPost(`/api/session/${encodeURIComponent(id)}/heartbeat`, {});
}

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function button(text, label) {
  const node = element('button', '', text);
  node.type = 'button';
  if (label) node.setAttribute('aria-label', label);
  return node;
}

function gathered(pc) {
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((resolve, reject) => {
    const changed = () => {
      if (pc.iceGatheringState === 'complete') { cleanup(); resolve(); }
      else if (pc.signalingState === 'closed') { cleanup(); reject(new Error('Connection closed')); }
    };
    const cleanup = () => {
      pc.removeEventListener('icegatheringstatechange', changed);
      pc.removeEventListener('signalingstatechange', changed);
    };
    pc.addEventListener('icegatheringstatechange', changed);
    pc.addEventListener('signalingstatechange', changed);
    changed();
  });
}

function cameraTile(camera) {
  const card = element('article', 'camera');
  card.tabIndex = 0;
  const head = element('div', 'camera-head');
  head.append(element('h2', '', camera.name));
  const expand = button('Expand');
  expand.className = 'expand-control';
  head.append(expand);
  const video = element('video');
  video.autoplay = true;
  video.playsInline = true;
  video.muted = true;
  const controls = element('div', 'controls');
  const profiles = element('select');
  profiles.setAttribute('aria-label', `Profile for ${camera.name}`);
  for (const profile of camera.profiles) {
    const option = element('option', '', profile.name);
    option.value = profile.token;
    profiles.append(option);
  }
  const play = button('Play');
  play.className = 'play-control';
  controls.append(profiles, play);
  const audio = element('div', 'audio');
  const mute = button('Unmute');
  mute.className = 'mute-control';
  const volumeLabel = element('label', '', 'Volume');
  const volume = element('input');
  volume.type = 'range'; volume.min = '0'; volume.max = '1'; volume.step = '0.05'; volume.value = '1';
  volumeLabel.append(volume); audio.append(mute, volumeLabel);
  const status = element('p', 'status', camera.profiles.length ? 'Stopped' : 'No profiles available');
  status.setAttribute('role', 'status');
  const ptz = element('div', 'ptz');
  ptz.setAttribute('aria-label', 'Pan and tilt controls');
  const directions = [
    ['up', '↑', 'Tilt up', 0, 1], ['left', '←', 'Pan left', -1, 0],
    ['down', '↓', 'Tilt down', 0, -1], ['right', '→', 'Pan right', 1, 0],
  ];
  const directionButtons = [];
  let current = null;
  let generation = 0;
  let held = null;
  let disposed = false;
  let restartTimer = null;

  function setStatus(text, error = false) {
    status.textContent = text;
    status.classList.toggle('error', error);
    status.classList.toggle('playing', text === 'Playing');
  }
  function selectedProfile() { return camera.profiles.find(profile => profile.token === profiles.value); }
  function update() {
    // Waiting to restart counts as playing: Stop cancels the restart.
    const active = current !== null || restartTimer !== null;
    play.textContent = active ? 'Stop' : 'Play';
    play.classList.toggle('is-active', active);
    play.disabled = !camera.profiles.length;
    const available = Boolean(current && current.id && selectedProfile()?.ptz);
    for (const control of directionButtons) control.disabled = !available;
    ptz.hidden = !available;
    help.hidden = ptz.hidden;
  }
  function queuePtz(session, x, y, keepalive = false) {
    if (!session.id) return;
    session.ptzPending++;
    session.ptzQueue = session.ptzQueue.then(() => jsonPost('/api/ptz', {
      camera_id: camera.id, profile_token: session.token, session_id: session.id, x, y,
    }, keepalive)).catch(error => {
      if (!disposed) setStatus(`PTZ: ${error.message}`, true);
    }).finally(() => { session.ptzPending--; });
  }
  function release(keepalive = false) {
    if (!held) return;
    clearInterval(held.timer);
    const session = held.session;
    held = null;
    queuePtz(session, 0, 0, keepalive);
  }
  function move(x, y, source) {
    if (!current?.id || !selectedProfile()?.ptz) return;
    if (held && held.source === source) return;
    release();
    const session = current;
    held = { session, source, timer: setInterval(() => {
      if (!session.ptzPending) queuePtz(session, x, y);
    }, 500) };
    queuePtz(session, x, y);
  }
  for (const [name, symbol, label, x, y] of directions) {
    const control = button(symbol, label);
    control.className = name;
    control.addEventListener('pointerdown', event => {
      if (event.button !== 0) return;
      event.preventDefault();
      control.setPointerCapture(event.pointerId);
      move(x, y, `pointer:${event.pointerId}`);
    });
    for (const eventName of ['pointerup', 'pointercancel', 'lostpointercapture']) {
      control.addEventListener(eventName, event => {
        if (held?.source === `pointer:${event.pointerId}`) release();
      });
    }
    directionButtons.push(control); ptz.append(control);
  }
  const help = element('p', 'ptz-help', 'Hold a direction or use arrow keys while this camera is focused.');
  const keys = { ArrowUp: [0, 1], ArrowDown: [0, -1], ArrowLeft: [-1, 0], ArrowRight: [1, 0] };
  function keydown(event) {
    if (!keys[event.key] || event.target.closest('select, input')) return;
    if (!current?.id || !selectedProfile()?.ptz) return;
    event.preventDefault();
    move(...keys[event.key], `key:${event.key}`);
  }
  function keyup(event) {
    if (held?.source === `key:${event.key}`) release();
  }
  function blur() { release(true); }
  card.addEventListener('keydown', keydown);
  card.addEventListener('focusout', event => {
    if (!card.contains(event.relatedTarget)) release();
  });
  window.addEventListener('keyup', keyup);
  window.addEventListener('blur', blur);

  // `keepalive` means the page is going away.
  function stop(keepalive = false) {
    ++generation;
    clearTimeout(restartTimer);
    restartTimer = null;
    const session = current;
    release(keepalive);
    current = null;
    video.srcObject = null;
    if (session) {
      clearInterval(session.heartbeat);
      clearTimeout(session.disconnectTimer);
      session.pc.close();
      if (session.id && keepalive) {
        // Send this now: behind queued pan/tilt requests it might never be sent,
        // and the session would hold a viewer slot until it expires.
        deleteSession(session.id, true).catch(() => {});
      } else if (session.id) {
        session.ptzQueue.then(() => deleteSession(session.id)).catch(error => {
          if (!disposed) setStatus(`Stopping session: ${error.message}`, true);
        });
      }
    }
    if (!disposed) { setStatus('Stopped'); update(); }
  }
  // Ends the current session and starts a new one after a delay that grows with
  // each attempt. `restarts` counts the attempts so far.
  function restart(restarts, reason) {
    stop();
    if (restarts >= MAX_RESTARTS) {
      setStatus(`${reason}. Press Play to try again.`, true);
      return;
    }
    const delay = Math.min(1000 * 2 ** restarts, MAX_RESTART_DELAY_MS);
    setStatus(`${reason}. Reconnecting in ${Math.round(delay / 1000)} s…`, true);
    restartTimer = setTimeout(() => {
      restartTimer = null;
      if (!disposed && current === null) start(restarts + 1);
    }, delay);
    update();
  }
  // The server ended the session, for example because the camera's settings changed
  // or the stream failed. The video would stay frozen, so start a new session.
  function sessionRemoved(session) {
    if (current !== session) return;
    const stable = session.connectedAt && Date.now() - session.connectedAt >= STABLE_SESSION_MS;
    restart(stable ? 0 : session.restarts, 'The session ended');
  }
  async function connectionLost(session, state) {
    if (current !== session) return;
    // If the server ended the session, start a new one; otherwise give up.
    let removed = false;
    if (session.id) {
      try { await sendHeartbeat(session.id); } catch (error) { removed = error.status === 404; }
    }
    if (current !== session) return;
    if (removed) sessionRemoved(session);
    else { stop(); setStatus(`Connection ${state}`, true); }
  }
  async function start(restarts = 0) {
    const profile = selectedProfile();
    if (!profile) return;
    clearTimeout(restartTimer);
    restartTimer = null;
    const myGeneration = ++generation;
    let pc;
    let session;
    try {
      pc = new RTCPeerConnection();
      session = {
        pc, token: profile.token, id: null, ptzQueue: Promise.resolve(), ptzPending: 0,
        heartbeat: null, disconnectTimer: null, connectedAt: null, restarts,
      };
      current = session;
      update(); setStatus('Connecting…');
      pc.addTransceiver('video', { direction: 'recvonly' });
      pc.addTransceiver('audio', { direction: 'recvonly' });
      const stream = new MediaStream();
      video.srcObject = stream;
      pc.addEventListener('track', event => {
        if (current !== session) return;
        stream.addTrack(event.track);
        video.play().catch(error => { if (current === session) setStatus(`Playback: ${error.message}`, true); });
      });
      pc.addEventListener('connectionstatechange', () => {
        if (current !== session) return;
        const state = pc.connectionState;
        clearTimeout(session.disconnectTimer);
        session.disconnectTimer = null;
        if (state === 'connected') {
          session.connectedAt ??= Date.now();
          setStatus('Playing');
        } else if (state === 'disconnected') {
          setStatus('Connection interrupted, waiting…');
          session.disconnectTimer = setTimeout(() => {
            session.disconnectTimer = null;
            if (pc.connectionState === 'disconnected') connectionLost(session, 'lost');
          }, DISCONNECT_GRACE_MS);
        } else if (state === 'failed' || state === 'closed') {
          connectionLost(session, state);
        }
      });
      await pc.setLocalDescription(await pc.createOffer());
      await gathered(pc);
      if (generation !== myGeneration) return;
      const result = await jsonPost('/api/session', {
        camera_id: camera.id, profile_token: profile.token, offer: pc.localDescription.sdp,
      });
      if (!result || !result.id || !result.answer) throw new Error('Invalid session response');
      if (generation !== myGeneration) {
        await deleteSession(result.id, true);
        return;
      }
      session.id = result.id;
      session.heartbeat = setInterval(() => {
        sendHeartbeat(session.id).catch(error => {
          if (current !== session) return;
          if (error.status === 404) sessionRemoved(session);
          else setStatus(`Session heartbeat: ${error.message}`, true);
        });
      }, 10000);
      update();
      await pc.setRemoteDescription({ type: 'answer', sdp: result.answer });
    } catch (error) {
      if (generation === myGeneration) {
        // A restart keeps trying, in case the camera is briefly unavailable.
        if (restarts > 0) restart(restarts, `Unable to play: ${error.message}`);
        else { stop(); setStatus(`Unable to play: ${error.message}`, true); }
      } else if (pc && pc.signalingState !== 'closed') pc.close();
    }
  }
  play.addEventListener('click', () => { if (current || restartTimer) stop(); else start(); });
  profiles.addEventListener('change', () => {
    const wasPlaying = Boolean(current || restartTimer);
    stop();
    if (wasPlaying) start();
  });
  expand.addEventListener('click', () => {
    const expanded = card.classList.toggle('expanded');
    expand.textContent = expanded ? 'Collapse' : 'Expand';
    expand.setAttribute('aria-expanded', String(expanded));
  });
  mute.addEventListener('click', () => {
    video.muted = !video.muted;
    mute.textContent = video.muted ? 'Unmute' : 'Mute';
  });
  volume.addEventListener('input', () => { video.volume = Number(volume.value); });
  card.append(head, video, controls, audio, ptz, help, status);
  update();
  return {
    card,
    dispose(keepalive = false) {
      disposed = true;
      stop(keepalive);
      window.removeEventListener('keyup', keyup);
      window.removeEventListener('blur', blur);
    },
  };
}

async function loadCameras() {
  const generation = ++refreshGeneration;
  refresh.disabled = true;
  message.className = '';
  message.textContent = 'Loading cameras…';
  try {
    const cameras = await request('/api/cameras');
    if (generation !== refreshGeneration) return;
    if (!Array.isArray(cameras)) throw new Error('Invalid camera list');
    const newTiles = cameras.map(cameraTile);
    for (const tile of tiles) tile.dispose();
    tiles = newTiles;
    grid.replaceChildren(...tiles.map(tile => tile.card));
    message.textContent = tiles.length ? '' : 'No cameras available.';
  } catch (error) {
    if (generation !== refreshGeneration) return;
    message.className = 'error';
    message.textContent = `Unable to load cameras: ${error.message}`;
  } finally {
    if (generation === refreshGeneration) refresh.disabled = false;
  }
}
refresh.addEventListener('click', loadCameras);
window.addEventListener('pagehide', () => {
  for (const tile of tiles) tile.dispose(true);
  tiles = [];
});
// A page restored from the back/forward cache has no tiles left: load them again.
window.addEventListener('pageshow', event => { if (event.persisted) loadCameras(); });
loadCameras();
