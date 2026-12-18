/*
 * Platform bindings for the Soil/Mu Arcade stream surface.
 *
 * All labels, layout, metrics fields and session copy are rendered by
 * arcade_library.soil. This file is deliberately limited to browser platform
 * APIs that Soil/Mu cannot call directly: WebTransport, WebCodecs, Web Audio,
 * Gamepad and Pointer Lock, plus small DOM metric updates.
 */
(() => {
  'use strict';

  const byId = (id) => document.getElementById(id);
  const statusEl = () => byId('arc-stream-status');
  const detailEl = () => byId('arc-stream-detail');
  const canvas = () => byId('arc-stream-canvas');

  const metrics = {
    phase: 'idle',
    sessionId: null,
    scope: 'test-pattern',
    transportReady: false,
    framesReceived: 0,
    framesDecoded: 0,
    keyframesDecoded: 0,
    framesDropped: 0,
    gaps: 0,
    latencyAvgMs: null,
    latencyMaxMs: 0,
    rttAvgMs: null,
    rttMaxMs: 0,
    audioDatagrams: 0,
    audioPacketsDecoded: 0,
    audioBytes: 0,
    inputDatagramsSent: 0,
    inputReleaseSessions: 0,
    inputSource: null,
    config: null,
    serverStatus: null,
    error: null,
  };
  window.__arcadeStreamMetrics = metrics;

  const state = {
    transport: null,
    datagramWriter: null,
    videoDecoder: null,
    audioDecoder: null,
    audioContext: null,
    recvTimes: new Map(),
    lastSeq: null,
    lastAudioSeq: null,
    pingSeq: 0,
    pingSentAt: new Map(),
    metricsTimer: null,
    inputTimer: null,
    statusTimer: null,
    session: null,
    stopping: false,
    decoderReadyResolve: null,
    audioReadyResolve: null,
    pendingAudio: [],
    audioPacketsBeforeDecoder: 0,
    keys: new Set(),
    destroyed: false,
  };

  function setPhase(phase, detail) {
    metrics.phase = phase;
    if (statusEl()) statusEl().textContent = phase.replace(/-/g, ' ');
    if (detail !== undefined && detailEl()) detailEl().textContent = detail;
  }

  function fmtMs(value) {
    return value === null || !Number.isFinite(value) ? '—' : `${value.toFixed(1)} ms`;
  }

  function updateMetricsDom() {
    const set = (id, value) => {
      const el = byId(id);
      if (el) el.textContent = value;
    };
    set('arc-stream-frames', `${metrics.framesDecoded} decoded / ${metrics.framesReceived} received`);
    set('arc-stream-latency', metrics.latencyAvgMs === null ? '—' : `${metrics.latencyAvgMs.toFixed(1)} ms avg · ${metrics.latencyMaxMs.toFixed(1)} ms max`);
    set('arc-stream-rtt', metrics.rttAvgMs === null ? '—' : `${metrics.rttAvgMs.toFixed(1)} ms avg · ${metrics.rttMaxMs.toFixed(1)} ms max`);
    set('arc-stream-drops', `${metrics.framesDropped} dropped · ${metrics.gaps} seq gaps`);
    set('arc-stream-audio', `${metrics.audioPacketsDecoded} decoded / ${metrics.audioDatagrams} datagrams`);
    const serverInput = metrics.serverStatus && metrics.serverStatus.input;
    const inputText = serverInput
      ? `${metrics.inputDatagramsSent} sent · ${serverInput.accepted} accepted · ${serverInput.rejected} rejected · ${serverInput.released ? 'released' : 'active'}`
      : `${metrics.inputDatagramsSent} sent · ${metrics.inputSource || 'idle'}`;
    set('arc-stream-input', inputText);
  }

  function updateDetail() {
    if (!detailEl()) return;
    const lines = [];
    if (metrics.sessionId) lines.push(`session: ${metrics.sessionId}`);
    lines.push(`phase: ${metrics.phase}`);
    if (metrics.config) {
      lines.push(`video: ${metrics.config.video.codec} ${metrics.config.video.width}x${metrics.config.video.height}@${metrics.config.video.fps}`);
      lines.push(`audio: ${metrics.config.audio.codec} ${metrics.config.audio.sample_rate}Hz/${metrics.config.audio.channels}ch`);
    }
    lines.push(`transport: ${metrics.transportReady ? 'WebTransport ready' : 'not connected'} (scope ${metrics.scope})`);
    if (metrics.error) lines.push(`error: ${metrics.error}`);
    if (metrics.serverStatus) {
      const status = metrics.serverStatus;
      lines.push(`server: ${status.state} frames=${status.video.frames_sent} keyframes=${status.video.keyframes_sent} audio=${status.audio.packets_sent}`);
      lines.push(`server input: accepted=${status.input.accepted} rejected=${status.input.rejected} released=${status.input.released} release_events=${status.input.release_events} host_input_injected=${status.input.host_input_injected}`);
      lines.push(`session ACL: scope=${status.session_acl.scope} launch=${status.session_acl.allow_launch} filesystem=${status.session_acl.allow_filesystem} credentials=${status.session_acl.allow_credentials}`);
      lines.push(`denied attempts observed: ${status.denied_attempts}`);
    }
    detailEl().textContent = lines.join('\n');
  }

  function pushLatency(latencyMs) {
    if (!Number.isFinite(latencyMs) || latencyMs <= 0) return;
    if (metrics.latencyAvgMs === null) metrics.latencyAvgMs = latencyMs;
    else metrics.latencyAvgMs = metrics.latencyAvgMs * 0.9 + latencyMs * 0.1;
    if (latencyMs > metrics.latencyMaxMs) metrics.latencyMaxMs = latencyMs;
  }

  function hexToBytes(hex) {
    if (typeof hex !== 'string' || hex.length % 2 !== 0) throw new Error('invalid certificate hash');
    const bytes = new Uint8Array(hex.length / 2);
    for (let i = 0; i < bytes.length; i += 1) {
      bytes[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    }
    return bytes;
  }

  function concatBytes(a, b) {
    if (a.length === 0) return b;
    const out = new Uint8Array(a.length + b.length);
    out.set(a, 0);
    out.set(b, a.length);
    return out;
  }

  function delay(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  function ensureAudioContext() {
    if (state.audioContext) return state.audioContext;
    const AudioCtor = window.AudioContext || window.webkitAudioContext;
    if (!AudioCtor) return null;
    state.audioContext = new AudioCtor({ latencyHint: 'interactive', sampleRate: 48000 });
    return state.audioContext;
  }

  function configureAudioDecoder(config) {
    if (!('AudioDecoder' in window)) {
      metrics.error = 'AudioDecoder unavailable';
      return;
    }
    const decoder = new AudioDecoder({
      output: (audioData) => {
        try {
          const ctx = ensureAudioContext();
          const channels = audioData.numberOfChannels;
          const frames = audioData.numberOfFrames;
          const sampleRate = audioData.sampleRate;
          if (ctx && frames > 0) {
            const buffer = ctx.createBuffer(channels, frames, sampleRate);
            for (let channel = 0; channel < channels; channel += 1) {
              const plane = new Float32Array(frames);
              audioData.copyTo(plane, { planeIndex: channel, format: 'f32-planar' });
              buffer.copyToChannel(plane, channel);
            }
            const source = ctx.createBufferSource();
            source.buffer = buffer;
            source.connect(ctx.destination);
            source.start();
          }
          metrics.audioPacketsDecoded += 1;
        } catch (error) {
          metrics.error = `audio output: ${error.message}`;
        } finally {
          audioData.close();
        }
      },
      error: (error) => {
        metrics.error = `AudioDecoder: ${error.message || error}`;
        updateDetail();
      },
    });
    decoder.configure({
      codec: 'opus',
      sampleRate: config.sample_rate,
      numberOfChannels: config.channels,
    });
    state.audioDecoder = decoder;
    metrics.audioCodec = 'opus';
    const pending = state.pendingAudio;
    state.pendingAudio = [];
    for (const packet of pending) {
      try {
        decoder.decode(new EncodedAudioChunk({
          type: 'key',
          timestamp: packet.ptsUs,
          duration: 20000,
          data: packet.data,
        }));
      } catch (error) {
        metrics.error = `Opus decode: ${error.message}`;
      }
    }
  }

  function configureVideoDecoder(config) {
    if (!('VideoDecoder' in window)) throw new Error('VideoDecoder unavailable');
    const description = Uint8Array.from(atob(config.video.description), (char) => char.charCodeAt(0));
    let decoder;
    decoder = new VideoDecoder({
      output: (frame) => {
        try {
          const recv = state.recvTimes.get(frame.timestamp);
          if (recv !== undefined) {
            pushLatency(performance.now() - recv);
            state.recvTimes.delete(frame.timestamp);
          } else {
            metrics.framesDropped += 1;
          }
          const target = canvas();
          const ctx = target && target.getContext('2d', { alpha: false });
          if (target && ctx) {
            ctx.drawImage(frame, 0, 0, target.width, target.height);
          }
          metrics.framesDecoded += 1;
          frame.close();
        } catch (error) {
          metrics.error = `video draw: ${error.message}`;
        }
      },
      error: (error) => {
        metrics.error = `VideoDecoder: ${error.message || error}`;
        updateDetail();
      },
    });
    decoder.configure({
      codec: config.video.codec,
      description: description.buffer,
      optimizeForLatency: true,
    });
    state.videoDecoder = decoder;
    metrics.config = config;
    if (state.decoderReadyResolve) state.decoderReadyResolve();
    updateDetail();
  }

  function handleStreamMessage(type, payload) {
    if (type === 1) {
      const config = JSON.parse(new TextDecoder().decode(payload));
      configureVideoDecoder(config);
      if (!state.audioDecoder) configureAudioDecoder(config.audio);
      setPhase('streaming', 'WebTransport connected; receiving NVENC H.264 access units and Opus datagrams.');
      return;
    }
    if (type === 2) {
      if (payload.length < 32) {
        metrics.framesDropped += 1;
        return;
      }
      const view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength);
      const seq = Number(view.getBigUint64(0, false));
      const ptsUs = Number(view.getBigUint64(8, false));
      const flags = view.getUint32(24, false);
      const length = view.getUint32(28, false);
      if (32 + length > payload.length) {
        metrics.framesDropped += 1;
        return;
      }
      if (state.lastSeq !== null && seq > state.lastSeq + 1) {
        metrics.gaps += seq - state.lastSeq - 1;
      }
      if (state.lastSeq === null || seq > state.lastSeq) state.lastSeq = seq;
      const key = (flags & 1) === 1;
      if (key) metrics.keyframesDecoded += 1;
      metrics.framesReceived += 1;
      state.recvTimes.set(ptsUs, performance.now());
      if (!state.videoDecoder || state.videoDecoder.state !== 'configured') return;
      try {
        state.videoDecoder.decode(new EncodedVideoChunk({
          type: key ? 'key' : 'delta',
          timestamp: ptsUs,
          duration: Math.round(1_000_000 / state.session.video.fps),
          data: payload.slice(32, 32 + length),
        }));
      } catch (error) {
        metrics.framesDropped += 1;
        metrics.error = `video decode: ${error.message}`;
      }
    }
  }

  async function readUniStream(stream) {
    const reader = stream.getReader();
    let pending = new Uint8Array(0);
    try {
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        pending = concatBytes(pending, value);
        while (pending.length >= 5) {
          const view = new DataView(pending.buffer, pending.byteOffset, pending.byteLength);
          const type = view.getUint8(0);
          const length = view.getUint32(1, false);
          if (pending.length < 5 + length) break;
          const payload = pending.slice(5, 5 + length);
          pending = pending.slice(5 + length);
          handleStreamMessage(type, payload);
        }
      }
    } catch (error) {
      if (!state.destroyed) metrics.error = `stream read: ${error.message}`;
    } finally {
      reader.releaseLock();
    }
  }

  async function readIncomingStreams(transport) {
    const reader = transport.incomingUnidirectionalStreams.getReader();
    try {
      while (!state.destroyed) {
        const { value: stream, done } = await reader.read();
        if (done) break;
        readUniStream(stream);
      }
    } catch (error) {
      if (!state.destroyed) metrics.error = `incoming streams: ${error.message}`;
    } finally {
      reader.releaseLock();
    }
  }

  async function readDatagrams(transport) {
    const reader = transport.datagrams.readable.getReader();
    try {
      while (!state.destroyed) {
        const { value, done } = await reader.read();
        if (done) break;
        if (!value || value.byteLength === 0) continue;
        if (value[0] === 0x70 && value[1] === 0x69) {
          const text = new TextDecoder().decode(value);
          if (text.startsWith('ping ')) {
            const parts = text.split(' ');
            const sentAt = Number(parts[2]);
            if (Number.isFinite(sentAt)) {
              const rtt = Math.max(0, Date.now() - sentAt);
              if (metrics.rttAvgMs === null) metrics.rttAvgMs = rtt;
              else metrics.rttAvgMs = metrics.rttAvgMs * 0.9 + rtt * 0.1;
              if (rtt > metrics.rttMaxMs) metrics.rttMaxMs = rtt;
            }
          }
          continue;
        }
        if (value[0] !== 2 || value.byteLength < 17) continue;
        const view = new DataView(value.buffer, value.byteOffset, value.byteLength);
        const seq = Number(view.getBigUint64(1, false));
        const ptsUs = Number(view.getBigUint64(9, false));
        if (state.lastAudioSeq !== null && seq > state.lastAudioSeq + 1) {
          metrics.audioGaps = (metrics.audioGaps || 0) + (seq - state.lastAudioSeq - 1);
        }
        if (state.lastAudioSeq === null || seq > state.lastAudioSeq) state.lastAudioSeq = seq;
        const opus = value.slice(17);
        metrics.audioDatagrams += 1;
        metrics.audioBytes += opus.byteLength;
        if (state.audioDecoder && state.audioDecoder.state === 'configured') {
          try {
            state.audioDecoder.decode(new EncodedAudioChunk({
              type: 'key',
              timestamp: ptsUs,
              duration: 20000,
              data: opus,
            }));
          } catch (error) {
            metrics.error = `audio decode: ${error.message}`;
          }
        } else {
          state.pendingAudio.push({ ptsUs, data: opus });
          if (state.pendingAudio.length > 50) state.pendingAudio.shift();
        }
      }
    } catch (error) {
      if (!state.destroyed) metrics.error = `datagrams: ${error.message}`;
    } finally {
      reader.releaseLock();
    }
  }

  async function sendDatagram(bytes) {
    if (!state.datagramWriter) throw new Error('datagram writer unavailable');
    await state.datagramWriter.write(bytes);
  }

  function collectInput(source) {
    const pads = typeof navigator.getGamepads === 'function'
      ? Array.from(navigator.getGamepads()).filter(Boolean)
      : [];
    const gamepads = pads.map((pad) => ({
      index: pad.index,
      id: pad.id,
      mapping: pad.mapping,
      connected: pad.connected,
      buttons: Array.from(pad.buttons).map((button) => ({ pressed: button.pressed, value: Number(button.value) })),
      axes: Array.from(pad.axes).map((axis) => Number(axis)),
    }));
    const pointerLocked = document.pointerLockElement === canvas();
    const keys = Array.from(state.keys);
    let inputSource = source || 'heartbeat';
    if (!source) {
      if (gamepads.length > 0) inputSource = 'gamepad';
      else if (pointerLocked) inputSource = 'pointer';
      else if (keys.length > 0) inputSource = 'keyboard';
    }
    metrics.inputSource = inputSource;
    return {
      type: 'input',
      seq: metrics.inputDatagramsSent + 1,
      source: inputSource,
      pointerLocked,
      keys,
      gamepads,
      client_ms: Date.now(),
    };
  }

  async function sendInput(source) {
    if (!state.transport || !state.datagramWriter) return;
    const payload = collectInput(source);
    try {
      await sendDatagram(new TextEncoder().encode(JSON.stringify(payload)));
      metrics.inputDatagramsSent += 1;
      if (payload.pointerLocked) {
        await sendDatagram(new TextEncoder().encode(JSON.stringify({
          type: 'input',
          seq: metrics.inputDatagramsSent + 1,
          source: 'pointer',
          pointerLocked: true,
          movement: { x: 0, y: 0 },
        })));
        metrics.inputDatagramsSent += 1;
      }
    } catch {
      // A closing transport is expected during stop.
    }
  }

  async function sendInputRelease(reason) {
    if (!state.transport || !state.datagramWriter) return;
    try {
      await sendDatagram(new TextEncoder().encode(JSON.stringify({
        type: 'input_release',
        seq: metrics.inputDatagramsSent + 1,
        source: reason,
        release_all: true,
        client_ms: Date.now(),
      })));
      metrics.inputDatagramsSent += 1;
      metrics.inputReleaseSessions += 1;
    } catch {
      // Ignore: disconnect still releases server-side session input.
    }
  }

  function startTimers() {
    stopTimers();
    state.pingSentAt.clear();
    state.metricsTimer = setInterval(() => {
      updateMetricsDom();
      updateDetail();
    }, 250);
    state.inputTimer = setInterval(() => { sendInput(); }, 150);
    state.statusTimer = setInterval(() => { sendDatagram(new TextEncoder().encode(`ping ${state.pingSeq += 1} ${Date.now()}`)).catch(() => {}); }, 500);
  }

  function stopTimers() {
    for (const key of ['metricsTimer', 'inputTimer', 'statusTimer']) {
      if (state[key]) clearInterval(state[key]);
      state[key] = null;
    }
  }

  async function refreshServerStatus() {
    if (!metrics.sessionId) return null;
    try {
      const response = await fetch(`/api/arcade/stream/status?session=${encodeURIComponent(metrics.sessionId)}`, { headers: { accept: 'application/json' } });
      if (!response.ok) return null;
      const status = await response.json();
      metrics.serverStatus = status;
      updateMetricsDom();
      updateDetail();
      return status;
    } catch {
      return null;
    }
  }

  async function stopStream(reason) {
    if (state.stopping || state.destroyed) return;
    state.stopping = true;
    setPhase('stopping', `Stopping disposable session (${reason}) and releasing scoped input.`);
    try {
      await sendInputRelease(reason);
      await delay(180);
    } finally {
      stopTimers();
      if (document.pointerLockElement === canvas() && document.exitPointerLock) {
        try { document.exitPointerLock(); } catch {}
      }
      try { state.videoDecoder && state.videoDecoder.state !== 'closed' && state.videoDecoder.close(); } catch {}
      try { state.audioDecoder && state.audioDecoder.state !== 'closed' && state.audioDecoder.close(); } catch {}
      state.destroyed = true;
      const transport = state.transport;
      state.transport = null;
      if (transport) {
        try { transport.close({ closeCode: 0, reason: 'client-stop' }); } catch {}
      }
      if (state.audioContext) {
        try { await state.audioContext.close(); } catch {}
        state.audioContext = null;
      }
      state.datagramWriter = null;
      await delay(250);
      await refreshServerStatus();
      setPhase('stopped', `Stopped (${reason}); scoped input released on server.`);
      state.stopping = false;
      state.destroyed = false;
      state.recvTimes.clear();
      state.lastSeq = null;
      state.lastAudioSeq = null;
      state.pendingAudio = [];
      updateMetricsDom();
      updateDetail();
    }
  }

  async function startStream() {
    if (state.transport || state.stopping) return;
    state.destroyed = false;
    stopTimers();
    state.recvTimes.clear();
    state.lastSeq = null;
    state.lastAudioSeq = null;
    state.pendingAudio = [];
    state.audioPacketsBeforeDecoder = 0;
    metrics.phase = 'requesting-session';
    metrics.sessionId = null;
    metrics.transportReady = false;
    metrics.framesReceived = 0;
    metrics.framesDecoded = 0;
    metrics.keyframesDecoded = 0;
    metrics.framesDropped = 0;
    metrics.gaps = 0;
    metrics.latencyAvgMs = null;
    metrics.latencyMaxMs = 0;
    metrics.rttAvgMs = null;
    metrics.rttMaxMs = 0;
    metrics.audioDatagrams = 0;
    metrics.audioPacketsDecoded = 0;
    metrics.audioBytes = 0;
    metrics.inputDatagramsSent = 0;
    metrics.inputReleaseSessions = 0;
    metrics.inputSource = null;
    metrics.config = null;
    metrics.serverStatus = null;
    metrics.error = null;
    updateMetricsDom();
    updateDetail();
    try {
      setPhase('requesting-session', 'Requesting a bounded test-pattern session grant from Loam.');
      const response = await fetch('/api/arcade/stream/session', {
        method: 'POST',
        headers: { 'content-type': 'application/json', accept: 'application/json' },
        body: '{}',
      });
      const descriptor = await response.json();
      if (!response.ok) throw new Error(descriptor.error || `session request HTTP ${response.status}`);
      state.session = descriptor;
      metrics.sessionId = descriptor.session_id;
      metrics.scope = descriptor.scope;

      if (!('WebTransport' in window)) throw new Error('WebTransport is not available in this browser');
      if (!('VideoDecoder' in window)) throw new Error('WebCodecs VideoDecoder is not available in this browser');
      ensureAudioContext();
      if (state.audioContext && state.audioContext.state === 'suspended') await state.audioContext.resume();
      const audio = descriptor.audio;
      if ('AudioDecoder' in window && audio) configureAudioDecoder(audio);

      const certHash = hexToBytes(descriptor.server_certificate_sha256_hex);
      setPhase('connecting', `Opening HTTP/3 WebTransport for session ${descriptor.session_id} (scope ${descriptor.scope}).`);
      const transport = new WebTransport(descriptor.url, {
        serverCertificateHashes: [{ algorithm: 'sha-256', value: certHash }],
      });
      state.transport = transport;
      await transport.ready;
      metrics.transportReady = true;
      state.datagramWriter = transport.datagrams.writable.getWriter();
      transport.closed.then(() => {
        if (!state.stopping && !state.destroyed) {
          metrics.error = 'transport closed unexpectedly';
          stopStream('transport-closed');
        }
      }).catch(() => {});
      readIncomingStreams(transport);
      readDatagrams(transport);
      startTimers();
      await sendInput('session-start');
      setPhase('connected', 'WebTransport connected; waiting for NVENC H.264 config and frames.');
      updateMetricsDom();
      updateDetail();
    } catch (error) {
      metrics.error = error && error.message ? error.message : String(error);
      setPhase('error', `Stream start failed: ${metrics.error}`);
      updateMetricsDom();
      updateDetail();
      if (state.transport) {
        try { state.transport.close({ closeCode: 0, reason: 'start-failed' }); } catch {}
        state.transport = null;
      }
      stopTimers();
    }
  }

  function bindPlatformInput() {
    const stage = canvas();
    if (stage) {
      stage.addEventListener('click', () => {
        if (!state.transport) return;
        if (stage.requestPointerLock) {
          try { stage.requestPointerLock(); } catch {}
        }
        sendInput('pointer');
      });
      stage.addEventListener('contextmenu', (event) => event.preventDefault());
    }
    window.addEventListener('keydown', (event) => {
      if (!state.transport) return;
      state.keys.add(event.code);
      sendInput('keyboard');
    });
    window.addEventListener('keyup', (event) => {
      if (!state.transport) return;
      state.keys.delete(event.code);
      sendInput('keyboard');
    });
    window.addEventListener('gamepadconnected', () => {
      if (state.transport) sendInput('gamepad');
    });
    window.addEventListener('pagehide', () => {
      if (state.transport) sendInputRelease('pagehide');
    });
  }

  function bindControls() {
    const start = byId('arc-stream-start');
    const stop = byId('arc-stream-stop');
    if (start) start.addEventListener('click', () => { startStream(); });
    if (stop) stop.addEventListener('click', () => { stopStream('operator-stop'); });
    bindPlatformInput();
    setPhase('idle', 'Platform bindings loaded. Soil/Mu owns this surface; no personal game data or saves are accessed.');
    updateMetricsDom();
    updateDetail();
  }

  // Expose an explicit test hook without creating a second control surface.
  window.__arcadeStreamBindings = {
    start: startStream,
    stop: (reason) => stopStream(reason || 'test-stop'),
    refreshStatus: refreshServerStatus,
    snapshot: () => JSON.parse(JSON.stringify(metrics)),
  };

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', bindControls);
  else bindControls();
})();
