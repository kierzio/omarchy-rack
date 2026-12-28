(() => {
  const { tools, domains, sonarProfiles, repoUrl } = window.OMARCHY_DATA;

  /* =========================================================================
     0. UTILITIES (Clipboard + Helpers)
     ========================================================================= */
  async function copyText(text, btn) {
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      document.body.removeChild(ta);
    }
    if (btn) {
      const orig = btn.textContent;
      btn.textContent = "Copied";
      btn.classList.add("copied");
      setTimeout(() => {
        btn.textContent = orig;
        btn.classList.remove("copied");
      }, 1500);
    }
  }

  document.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-copy]");
    if (btn) copyText(btn.getAttribute("data-copy"), btn);
  });

  /* =========================================================================
     1. HERO INTERACTIVE CONSOLE — prism-desk 5-SHADER PROCEDURAL ENGINE
     ========================================================================= */
  const prismCanvas = document.getElementById("prismCanvas");
  const prismCtx = prismCanvas.getContext("2d");
  const prismState = {
    shader: "audio-aurora",
    rms: 0.42,
    beat: 0.55,
    temp: 54,
    t: 0
  };

  const prismRms = document.getElementById("prismRms");
  const prismBeat = document.getElementById("prismBeat");
  const prismTemp = document.getElementById("prismTemp");
  const prismRmsVal = document.getElementById("prismRmsVal");
  const prismBeatVal = document.getElementById("prismBeatVal");
  const prismTempVal = document.getElementById("prismTempVal");
  const prismHudMode = document.getElementById("prismHudMode");
  const prismHudSignal = document.getElementById("prismHudSignal");
  const prismHudGpu = document.getElementById("prismHudGpu");

  document.getElementById("prismShaderTabs").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-shader]");
    if (!btn) return;
    document.querySelectorAll("#prismShaderTabs .chip-btn").forEach((b) => b.classList.remove("active"));
    btn.classList.add("active");
    prismState.shader = btn.dataset.shader;
    prismHudMode.textContent = `${prismState.shader} · 144 Hz`;
  });

  function syncPrismSliders() {
    prismState.rms = Number(prismRms.value) / 100;
    prismState.beat = Number(prismBeat.value) / 100;
    prismState.temp = Number(prismTemp.value);
    prismRmsVal.textContent = `${prismRms.value}%`;
    prismBeatVal.textContent = `${prismBeat.value}%`;
    prismTempVal.textContent = `${prismTemp.value}°C`;
    prismHudGpu.textContent = `GPU ${prismState.temp}°C · wlr-layer-shell`;
  }
  [prismRms, prismBeat, prismTemp].forEach((el) => el.addEventListener("input", syncPrismSliders));

  function drawPrismFrame(ts) {
    prismState.t = ts * 0.001;
    const w = prismCanvas.width;
    const h = prismCanvas.height;
    const { shader, rms, beat, temp, t } = prismState;
    const pulse = Math.pow(0.5 + 0.5 * Math.sin(t * 4.2), 3) * beat;
    const tempNorm = (temp - 30) / 60;

    if (Math.floor(ts / 120) !== Math.floor((ts - 16) / 120)) {
      const liveRms = Math.min(1, rms * (0.75 + 0.25 * Math.sin(t * 3.1)));
      prismHudSignal.textContent = `RMS ${liveRms.toFixed(2)} · BEAT ${pulse.toFixed(2)}`;
    }

    prismCtx.clearRect(0, 0, w, h);

    if (shader === "audio-aurora") {
      // Deep Arctic night sky
      const sky = prismCtx.createLinearGradient(0, 0, 0, h);
      sky.addColorStop(0, "#030712");
      sky.addColorStop(0.62, "#071324");
      sky.addColorStop(1, "#040811");
      prismCtx.fillStyle = sky;
      prismCtx.fillRect(0, 0, w, h);

      // Stars
      prismCtx.fillStyle = "rgba(226,232,240,0.45)";
      for (let i = 0; i < 42; i++) {
        const sx = (i * 97.3) % w;
        const sy = (i * 43.1) % (h * 0.52);
        prismCtx.fillRect(sx, sy, i % 3 === 0 ? 1.8 : 1.1, i % 3 === 0 ? 1.8 : 1.1);
      }

      // Flowing polar curtains
      const horizonY = h * 0.68;
      for (let layer = 0; layer < 3; layer++) {
        prismCtx.beginPath();
        for (let x = 0; x <= w; x += 8) {
          const nx = x / w;
          const wave =
            Math.sin(nx * (4.5 + layer * 1.4) + t * (0.7 + layer * 0.22) + layer * 1.7) * (24 + rms * 46) +
            Math.cos(nx * 10 - t * 1.1) * (8 + pulse * 18);
          const y = h * (0.28 + layer * 0.09) + wave;
          if (x === 0) prismCtx.moveTo(x, y);
          else prismCtx.lineTo(x, y);
        }
        prismCtx.lineTo(w, horizonY);
        prismCtx.lineTo(0, horizonY);
        prismCtx.closePath();

        const g = prismCtx.createLinearGradient(0, h * 0.1, 0, horizonY);
        if (layer === 0) {
          g.addColorStop(0, `rgba(52, 211, 153, ${0.42 + pulse * 0.35})`);
          g.addColorStop(0.5, `rgba(34, 211, 238, ${0.22 + rms * 0.2})`);
          g.addColorStop(1, "rgba(7, 19, 36, 0)");
        } else if (layer === 1) {
          g.addColorStop(0, `rgba(34, 211, 238, ${0.35 + rms * 0.28})`);
          g.addColorStop(0.55, `rgba(167, 139, 250, ${0.18 + tempNorm * 0.2})`);
          g.addColorStop(1, "rgba(7, 19, 36, 0)");
        } else {
          g.addColorStop(0, `rgba(167, 139, 250, ${0.25 + tempNorm * 0.25})`);
          g.addColorStop(1, "rgba(4, 8, 17, 0)");
        }
        prismCtx.fillStyle = g;
        prismCtx.fill();
      }

      // Lofoten mountain ridge
      prismCtx.beginPath();
      prismCtx.moveTo(0, horizonY);
      const peaks = [
        [0.08, 0.56], [0.18, 0.62], [0.29, 0.49], [0.41, 0.61],
        [0.54, 0.46], [0.66, 0.58], [0.78, 0.51], [0.91, 0.60], [1, 0.55]
      ];
      for (const [px, py] of peaks) prismCtx.lineTo(px * w, py * h);
      prismCtx.lineTo(w, horizonY);
      prismCtx.closePath();
      prismCtx.fillStyle = "#04070d";
      prismCtx.fill();

      // Lake reflection ripples
      prismCtx.fillStyle = "#050b14";
      prismCtx.fillRect(0, horizonY, w, h - horizonY);
      for (let y = horizonY + 4; y < h; y += 6) {
        const depth = (y - horizonY) / (h - horizonY);
        const alpha = (1 - depth) * (0.24 + pulse * 0.2);
        prismCtx.fillStyle = y % 12 === 0 ? `rgba(52,211,153,${alpha})` : `rgba(34,211,238,${alpha * 0.8})`;
        const rx = w * 0.14 + Math.sin(t * 2 + y * 0.25) * 18;
        prismCtx.fillRect(rx, y, w * 0.72 * (1 - depth * 0.35), 2);
      }
    } else if (shader === "cyber-grid") {
      const bg = prismCtx.createLinearGradient(0, 0, 0, h);
      bg.addColorStop(0, "#06040f");
      bg.addColorStop(0.54, "#1a0c2e");
      bg.addColorStop(0.55, "#080612");
      bg.addColorStop(1, "#04050b");
      prismCtx.fillStyle = bg;
      prismCtx.fillRect(0, 0, w, h);

      const hy = h * 0.55;
      // Striped synthwave sun
      const sunR = 62 + pulse * 14;
      const sunG = prismCtx.createLinearGradient(w / 2, hy - sunR * 1.4, w / 2, hy);
      sunG.addColorStop(0, "#f59e0b");
      sunG.addColorStop(1, "#f43f5e");
      prismCtx.save();
      prismCtx.beginPath();
      prismCtx.arc(w / 2, hy - 14, sunR, Math.PI, 0);
      prismCtx.closePath();
      prismCtx.clip();
      prismCtx.fillStyle = sunG;
      prismCtx.fillRect(w / 2 - sunR, hy - sunR - 14, sunR * 2, sunR);
      prismCtx.fillStyle = "#160a26";
      for (let sy = hy - 18; sy > hy - sunR - 10; sy -= 10) {
        prismCtx.fillRect(w / 2 - sunR, sy, sunR * 2, 3);
      }
      prismCtx.restore();

      // Equalizer skyline along horizon
      const bars = 36;
      const bw = w / bars;
      prismCtx.fillStyle = "rgba(34, 211, 238, 0.72)";
      for (let i = 0; i < bars; i++) {
        const amp = (0.2 + rms * 0.8) * (0.4 + 0.6 * Math.abs(Math.sin(t * 3.5 + i * 0.6)));
        const bh = 8 + amp * (42 + pulse * 26);
        prismCtx.fillRect(i * bw + 2, hy - bh, bw - 4, bh);
      }

      // Perspective floor grid
      prismCtx.strokeStyle = `rgba(34, 211, 238, ${0.38 + rms * 0.35})`;
      prismCtx.lineWidth = 1;
      for (let i = -10; i <= 10; i++) {
        prismCtx.beginPath();
        prismCtx.moveTo(w / 2 + i * 18, hy);
        prismCtx.lineTo(w / 2 + i * 135, h);
        prismCtx.stroke();
      }
      for (let j = 0; j < 12; j++) {
        const p = ((j / 12) + (t * 0.35) % (1 / 12));
        const y = hy + Math.pow(p, 2.1) * (h - hy);
        prismCtx.beginPath();
        prismCtx.moveTo(0, y);
        prismCtx.lineTo(w, y);
        prismCtx.stroke();
      }
    } else if (shader === "nebula-pulse") {
      prismCtx.fillStyle = "#05070e";
      prismCtx.fillRect(0, 0, w, h);
      const blobs = [
        { x: 0.32 + Math.sin(t * 0.5) * 0.12, y: 0.45 + Math.cos(t * 0.4) * 0.1, r: 170 + rms * 75, c: "rgba(34,211,238,0.28)" },
        { x: 0.68 + Math.cos(t * 0.45) * 0.1, y: 0.52 + Math.sin(t * 0.6) * 0.12, r: 180 + pulse * 90, c: "rgba(167,139,250,0.32)" },
        { x: 0.5 + Math.sin(t * 0.7) * 0.08, y: 0.48, r: 120 + pulse * 100, c: `rgba(245,158,11,${0.12 + tempNorm * 0.25})` }
      ];
      for (const b of blobs) {
        const rg = prismCtx.createRadialGradient(b.x * w, b.y * h, 8, b.x * w, b.y * h, b.r);
        rg.addColorStop(0, b.c);
        rg.addColorStop(1, "rgba(5,7,14,0)");
        prismCtx.fillStyle = rg;
        prismCtx.fillRect(0, 0, w, h);
      }
      // Beat shockwave rings
      for (let r = 0; r < 3; r++) {
        const rad = ((t * 95 + r * 110) % 290) + 18;
        const alpha = (1 - rad / 310) * (0.28 + pulse * 0.5);
        prismCtx.beginPath();
        prismCtx.arc(w / 2, h / 2, rad, 0, Math.PI * 2);
        prismCtx.strokeStyle = `rgba(34, 211, 238, ${alpha})`;
        prismCtx.lineWidth = 1.4;
        prismCtx.stroke();
      }
    } else if (shader === "thermal-wave") {
      prismCtx.fillStyle = "#07090f";
      prismCtx.fillRect(0, 0, w, h);
      const rings = 16;
      for (let i = 0; i < rings; i++) {
        const ratio = i / rings;
        const rHue = 195 - tempNorm * 165 + ratio * 28;
        prismCtx.strokeStyle = `hsla(${rHue}, 85%, ${46 + ratio * 18}%, ${0.35 + rms * 0.45})`;
        prismCtx.lineWidth = 1.4;
        prismCtx.beginPath();
        const baseY = (i + 1) * (h / (rings + 1));
        for (let x = 0; x <= w; x += 10) {
          const nx = x / w;
          const elevation =
            Math.sin(nx * 6 + t * (0.8 + tempNorm) + i * 0.42) * (14 + rms * 26) +
            Math.cos(nx * 13 - t * 1.2 + i) * (5 + pulse * 12);
          const y = baseY + elevation;
          if (x === 0) prismCtx.moveTo(x, y);
          else prismCtx.lineTo(x, y);
        }
        prismCtx.stroke();
      }
    } else {
      // minimal-horizon
      const g = prismCtx.createLinearGradient(0, 0, 0, h);
      g.addColorStop(0, "#070b14");
      g.addColorStop(0.68, "#101b2d");
      g.addColorStop(1, "#07090d");
      prismCtx.fillStyle = g;
      prismCtx.fillRect(0, 0, w, h);

      const cy = h * 0.58;
      prismCtx.strokeStyle = "rgba(148, 163, 184, 0.18)";
      prismCtx.beginPath();
      prismCtx.moveTo(0, cy);
      prismCtx.lineTo(w, cy);
      prismCtx.stroke();

      prismCtx.strokeStyle = "#22d3ee";
      prismCtx.lineWidth = 2;
      prismCtx.beginPath();
      for (let x = 0; x <= w; x += 4) {
        const nx = x / w;
        const env = Math.sin(nx * Math.PI);
        const y = cy + Math.sin(nx * 18 - t * 4.5) * env * (12 + rms * 48) + Math.sin(nx * 41 + t * 7) * env * (pulse * 18);
        if (x === 0) prismCtx.moveTo(x, y);
        else prismCtx.lineTo(x, y);
      }
      prismCtx.stroke();
    }

    requestAnimationFrame(drawPrismFrame);
  }
  requestAnimationFrame(drawPrismFrame);

  /* =========================================================================
     2. LIVE LAB TAB SWITCHER
     ========================================================================= */
  function activateLab(id) {
    document.querySelectorAll(".lab-tab").forEach((t) => t.classList.toggle("active", t.dataset.lab === id));
    document.querySelectorAll(".lab-pane").forEach((p) => p.classList.toggle("active", p.id === `lab-${id}`));
    if (id === "sonar-room") drawSonarCurve();
  }

  document.querySelectorAll(".lab-tab").forEach((tab) => {
    tab.addEventListener("click", () => activateLab(tab.dataset.lab));
  });

  /* =========================================================================
     3. LIVE LAB 1: stemwire 4-STEM MIXER + OPTIONAL WEB AUDIO SYNTH
     ========================================================================= */
  const stemNames = ["vocals", "drums", "bass", "other"];
  const stemColors = { vocals: "#22d3ee", drums: "#f59e0b", bass: "#34d399", other: "#a78bfa" };
  const stemState = {
    gains: { vocals: 0, drums: 0, bass: 0, other: 0 },
    muted: { vocals: false, drums: false, bass: false, other: false },
    solo: { vocals: false, drums: false, bass: false, other: false },
    bypass: false,
    playing: false
  };

  const stemPresets = {
    flat: { vocals: 0, drums: 0, bass: 0, other: 0 },
    karaoke: { vocals: -60, drums: 0, bass: 0, other: 0 },
    "drums-only": { vocals: -60, drums: 2, bass: -60, other: -60 },
    "bass-isolate": { vocals: -60, drums: -18, bass: 3, other: -60 },
    acapella: { vocals: 2, drums: -60, bass: -60, other: -60 }
  };

  const stemChannelsEl = document.getElementById("stemChannels");
  const stemCliEcho = document.getElementById("stemCliEcho");
  const stemBypassBtn = document.getElementById("stemBypassBtn");
  const stemScope = document.getElementById("stemScope");
  const stemScopeCtx = stemScope.getContext("2d");

  function effectiveLinear(stem) {
    if (stemState.bypass) return 1.0;
    const anySolo = stemNames.some((s) => stemState.solo[s]);
    if (anySolo && !stemState.solo[stem]) return 0;
    if (stemState.muted[stem]) return 0;
    const db = stemState.gains[stem];
    if (db <= -60) return 0;
    return Math.pow(10, db / 20);
  }

  function renderStemChannels() {
    stemChannelsEl.innerHTML = stemNames
      .map((s) => {
        const db = stemState.gains[s];
        const dbTxt = db <= -60 ? "-∞ dB" : `${db > 0 ? "+" : ""}${db} dB`;
        return `
          <div class="channel-strip" data-stem="${s}">
            <span class="channel-name" style="color:${stemColors[s]}">${s}</span>
            <span class="channel-db" id="db-${s}">${dbTxt}</span>
            <div class="fader-meter-row">
              <input type="range" class="v-fader" min="-60" max="12" step="1" value="${db}" data-fader="${s}" aria-label="${s} gain dB" />
              <div class="meter-bar"><div class="meter-fill" id="meter-${s}"></div></div>
            </div>
            <div class="ms-row">
              <button type="button" class="ms-btn ${stemState.muted[s] ? "mute-on" : ""}" data-mute="${s}">M</button>
              <button type="button" class="ms-btn ${stemState.solo[s] ? "solo-on" : ""}" data-solo="${s}">S</button>
            </div>
          </div>`;
      })
      .join("");
  }
  renderStemChannels();

  stemChannelsEl.addEventListener("input", (e) => {
    const f = e.target.closest("[data-fader]");
    if (!f) return;
    const s = f.dataset.fader;
    const val = Number(f.value);
    stemState.gains[s] = val;
    document.getElementById(`db-${s}`).textContent = val <= -60 ? "-∞ dB" : `${val > 0 ? "+" : ""}${val} dB`;
    stemCliEcho.textContent = `$ stemwire set ${s} ${val}`;
    updateWebAudioGains();
  });

  stemChannelsEl.addEventListener("click", (e) => {
    const m = e.target.closest("[data-mute]");
    const s = e.target.closest("[data-solo]");
    if (m) {
      const k = m.dataset.mute;
      stemState.muted[k] = !stemState.muted[k];
      m.classList.toggle("mute-on", stemState.muted[k]);
      stemCliEcho.textContent = `$ stemwire set ${k} ${stemState.muted[k] ? "mute" : "unmute"}`;
      updateWebAudioGains();
    } else if (s) {
      const k = s.dataset.solo;
      stemState.solo[k] = !stemState.solo[k];
      s.classList.toggle("solo-on", stemState.solo[k]);
      stemCliEcho.textContent = `$ stemwire set ${k} ${stemState.solo[k] ? "solo" : "unsolo"}`;
      updateWebAudioGains();
    }
  });

  document.getElementById("stemPresets").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-preset]");
    if (!btn) return;
    const p = btn.dataset.preset;
    document.querySelectorAll("#stemPresets .chip-btn").forEach((b) => b.classList.remove("active"));
    btn.classList.add("active");
    stemNames.forEach((n) => {
      stemState.gains[n] = stemPresets[p][n];
      stemState.muted[n] = false;
      stemState.solo[n] = false;
    });
    stemState.bypass = false;
    stemBypassBtn.textContent = "Bypass: OFF";
    renderStemChannels();
    stemCliEcho.textContent = `$ stemwire preset ${p}`;
    updateWebAudioGains();
  });

  stemBypassBtn.addEventListener("click", () => {
    stemState.bypass = !stemState.bypass;
    stemBypassBtn.textContent = `Bypass: ${stemState.bypass ? "ON" : "OFF"}`;
    stemCliEcho.textContent = `$ stemwire bypass ${stemState.bypass ? "on" : "off"}`;
    updateWebAudioGains();
  });

  // Optional 4-stem Web Audio synth loop
  let audioCtx = null;
  let stemNodes = null;
  let synthTimer = null;
  let synthStep = 0;

  function updateWebAudioGains() {
    if (!audioCtx || !stemNodes) return;
    const now = audioCtx.currentTime;
    stemNames.forEach((s) => {
      const target = Math.min(1.8, effectiveLinear(s)) * (s === "bass" ? 0.28 : s === "drums" ? 0.34 : 0.2);
      stemNodes[s].gain.setTargetAtTime(target, now, 0.03);
    });
  }

  function triggerSynthStep() {
    if (!audioCtx || !stemNodes) return;
    const now = audioCtx.currentTime;
    const step = synthStep % 16;

    // Drums: kick on 0, 4, 8, 12; crisp hi-hat on offbeats
    if (step % 4 === 0) {
      const osc = audioCtx.createOscillator();
      const g = audioCtx.createGain();
      osc.frequency.setValueAtTime(135, now);
      osc.frequency.exponentialRampToValueAtTime(38, now + 0.14);
      g.gain.setValueAtTime(0.9, now);
      g.gain.exponentialRampToValueAtTime(0.001, now + 0.16);
      osc.connect(g).connect(stemNodes.drums);
      osc.start(now);
      osc.stop(now + 0.17);
    } else if (step % 2 === 1) {
      const buf = audioCtx.createBuffer(1, audioCtx.sampleRate * 0.04, audioCtx.sampleRate);
      const data = buf.getChannelData(0);
      for (let i = 0; i < data.length; i++) data[i] = (Math.random() * 2 - 1) * Math.exp(-i / 220);
      const src = audioCtx.createBufferSource();
      src.buffer = buf;
      const hp = audioCtx.createBiquadFilter();
      hp.type = "highpass";
      hp.frequency.value = 6500;
      const g = audioCtx.createGain();
      g.gain.value = 0.25;
      src.connect(hp).connect(g).connect(stemNodes.drums);
      src.start(now);
    }

    // Bass: warm sub groove
    const bassNotes = [55, 55, 0, 55, 65.41, 0, 73.42, 0, 55, 0, 82.41, 0, 73.42, 65.41, 0, 61.74];
    if (bassNotes[step]) {
      const osc = audioCtx.createOscillator();
      osc.type = "triangle";
      osc.frequency.setValueAtTime(bassNotes[step], now);
      const lp = audioCtx.createBiquadFilter();
      lp.type = "lowpass";
      lp.frequency.value = 190;
      const g = audioCtx.createGain();
      g.gain.setValueAtTime(0.85, now);
      g.gain.exponentialRampToValueAtTime(0.01, now + 0.22);
      osc.connect(lp).connect(g).connect(stemNodes.bass);
      osc.start(now);
      osc.stop(now + 0.23);
    }

    // Vocals: formant bandpass lead melody
    const leadNotes = [440, 0, 523.25, 0, 587.33, 523.25, 0, 440, 659.25, 0, 587.33, 0, 523.25, 0, 440, 0];
    if (leadNotes[step]) {
      const osc = audioCtx.createOscillator();
      osc.type = "sawtooth";
      osc.frequency.setValueAtTime(leadNotes[step], now);
      const bp = audioCtx.createBiquadFilter();
      bp.type = "bandpass";
      bp.frequency.value = 1150;
      bp.Q.value = 2.8;
      const g = audioCtx.createGain();
      g.gain.setValueAtTime(0.42, now);
      g.gain.exponentialRampToValueAtTime(0.01, now + 0.24);
      osc.connect(bp).connect(g).connect(stemNodes.vocals);
      osc.start(now);
      osc.stop(now + 0.25);
    }

    // Other: stereo chord stab on beat 0 & 8
    if (step === 0 || step === 8) {
      [220, 261.63, 329.63, 392].forEach((freq) => {
        const osc = audioCtx.createOscillator();
        osc.type = "sine";
        osc.frequency.value = freq;
        const g = audioCtx.createGain();
        g.gain.setValueAtTime(0.18, now);
        g.gain.exponentialRampToValueAtTime(0.005, now + 0.72);
        osc.connect(g).connect(stemNodes.other);
        osc.start(now);
        osc.stop(now + 0.74);
      });
    }

    synthStep++;
  }

  const stemAudioToggle = document.getElementById("stemAudioToggle");
  stemAudioToggle.addEventListener("click", () => {
    if (!stemState.playing) {
      if (!audioCtx) {
        const Ctx = window.AudioContext || window.webkitAudioContext;
        audioCtx = new Ctx();
        stemNodes = {};
        stemNames.forEach((s) => {
          const g = audioCtx.createGain();
          g.connect(audioCtx.destination);
          stemNodes[s] = g;
        });
      }
      if (audioCtx.state === "suspended") audioCtx.resume();
      updateWebAudioGains();
      stemState.playing = true;
      stemAudioToggle.textContent = "■ Stop 4-Stem Synth";
      triggerSynthStep();
      synthTimer = setInterval(triggerSynthStep, 135);
    } else {
      stemState.playing = false;
      stemAudioToggle.textContent = "▶ Play 4-Stem Synth";
      clearInterval(synthTimer);
    }
  });

  // Live stem meters + STFT spectrum animation
  function drawStemMeters(ts) {
    const t = ts * 0.001;
    const baseEnergy = {
      vocals: 0.45 + 0.35 * Math.abs(Math.sin(t * 2.7 + 0.5)),
      drums: 0.25 + 0.65 * Math.pow(Math.max(0, Math.sin(t * 7.2)), 4),
      bass: 0.52 + 0.32 * Math.abs(Math.sin(t * 3.6)),
      other: 0.4 + 0.22 * Math.sin(t * 1.9 + 1.2)
    };

    stemNames.forEach((s) => {
      const fill = document.getElementById(`meter-${s}`);
      if (fill) {
        const level = Math.min(1, baseEnergy[s] * Math.min(1.5, effectiveLinear(s)));
        fill.style.height = `${Math.round(level * 100)}%`;
      }
    });

    // Spectrum canvas
    const w = stemScope.width;
    const h = stemScope.height;
    stemScopeCtx.fillStyle = "#05070a";
    stemScopeCtx.fillRect(0, 0, w, h);

    // Subtle grid
    stemScopeCtx.strokeStyle = "rgba(255,255,255,0.05)";
    stemScopeCtx.lineWidth = 1;
    for (let y = 24; y < h; y += 30) {
      stemScopeCtx.beginPath();
      stemScopeCtx.moveTo(0, y);
      stemScopeCtx.lineTo(w, y);
      stemScopeCtx.stroke();
    }

    const bins = 48;
    const bw = (w - 16) / bins;
    for (let i = 0; i < bins; i++) {
      const f = i / bins;
      let stemKey = "other";
      if (f < 0.18) stemKey = "bass";
      else if (f >= 0.18 && f < 0.52) stemKey = "vocals";
      else if (f >= 0.52 && f < 0.78) stemKey = "drums";

      const gain = Math.min(1.6, effectiveLinear(stemKey));
      const shape = 0.35 + 0.65 * Math.abs(Math.sin(t * (3.2 + (i % 5) * 0.7) + i * 0.55));
      const bh = Math.max(2, Math.min(h - 14, shape * baseEnergy[stemKey] * gain * (h - 22)));
      stemScopeCtx.fillStyle = stemColors[stemKey];
      stemScopeCtx.globalAlpha = gain > 0 ? 0.85 : 0.14;
      stemScopeCtx.fillRect(8 + i * bw, h - bh - 6, bw - 2.5, bh);
    }
    stemScopeCtx.globalAlpha = 1;

    requestAnimationFrame(drawStemMeters);
  }
  requestAnimationFrame(drawStemMeters);

  /* =========================================================================
     4. LIVE LAB 2: swarm-arena F1 PIT WALL SIMULATOR
     ========================================================================= */
  const arenaDriversTemplate = [
    { name: "claude", runner: "claude-sonnet", targetTime: 4.1, pass: true, tests: "18/18", diff: "+42 -7", pts: 96.4 },
    { name: "qwen4", runner: "local llama.cpp", targetTime: 5.4, pass: true, tests: "18/18", diff: "+59 -12", pts: 90.8 },
    { name: "codex", runner: "codex cli", targetTime: 6.2, pass: true, tests: "17/18", diff: "+74 -19", pts: 82.1 },
    { name: "ollama", runner: "qwen3.5:9b", targetTime: 7.0, pass: false, tests: "14/18", diff: "+38 -25", pts: 28.5 }
  ];

  let arenaTimer = null;
  let arenaState = [];
  let arenaElapsed = 0;

  const arenaRows = document.getElementById("arenaRows");
  const arenaClock = document.getElementById("arenaClock");
  const arenaLog = document.getElementById("arenaLog");

  function resetArena() {
    clearInterval(arenaTimer);
    arenaTimer = null;
    arenaElapsed = 0;
    arenaClock.textContent = "0.0s";
    arenaState = arenaDriversTemplate.map((d) => ({
      ...d,
      status: "READY",
      elapsed: 0,
      verify: "—",
      shownDiff: "—",
      shownPts: "—"
    }));
    renderArenaRows();
    arenaLog.textContent = 'Ready in isolated git worktrees (~/.cache/swarm-arena). Click "Launch Race" to start all 4 agents concurrently.';
  }

  function renderArenaRows() {
    const sorted = [...arenaState].sort((a, b) => {
      const pa = typeof a.shownPts === "number" ? a.shownPts : -1;
      const pb = typeof b.shownPts === "number" ? b.shownPts : -1;
      return pb - pa;
    });
    arenaRows.innerHTML = sorted
      .map((d, idx) => {
        let badgeCls = "state-running";
        if (d.verify === "PASS") badgeCls = "state-pass";
        else if (d.verify === "FAIL") badgeCls = "state-fail";
        return `
          <tr>
            <td style="color:${idx === 0 && d.verify === "PASS" ? "var(--accent-amber)" : "var(--text-muted)"}">P${idx + 1}</td>
            <td style="color:#fff;font-weight:600">${d.name}</td>
            <td style="color:var(--text-muted)">${d.runner}</td>
            <td><span class="state-pill ${badgeCls}">${d.status}</span></td>
            <td>${d.elapsed.toFixed(1)}s</td>
            <td style="color:${d.verify === "PASS" ? "var(--accent-emerald)" : d.verify === "FAIL" ? "var(--accent-red)" : "var(--text-muted)"}">${d.verify} ${d.verify !== "—" ? `(${d.tests})` : ""}</td>
            <td style="color:var(--text-secondary)">${d.shownDiff}</td>
            <td style="color:#fff;font-weight:600">${typeof d.shownPts === "number" ? d.shownPts.toFixed(1) : "—"}</td>
          </tr>`;
      })
      .join("");
  }

  document.getElementById("arenaStartBtn").addEventListener("click", () => {
    resetArena();
    arenaState.forEach((d) => (d.status = "CODING"));
    arenaLog.textContent = "[0.0s] Spawned 4 git worktrees from HEAD. HTTP runners sandboxed via bubblewrap (no network).";
    arenaTimer = setInterval(() => {
      arenaElapsed += 0.2;
      arenaClock.textContent = `${arenaElapsed.toFixed(1)}s`;
      let allDone = true;
      arenaState.forEach((d) => {
        if (arenaElapsed < d.targetTime - 0.8) {
          d.elapsed = arenaElapsed;
          d.status = "CODING";
          allDone = false;
        } else if (arenaElapsed < d.targetTime) {
          d.elapsed = arenaElapsed;
          d.status = "VERIFYING";
          allDone = false;
        } else if (d.verify === "—") {
          d.elapsed = d.targetTime;
          d.status = "FINISHED";
          d.verify = d.pass ? "PASS" : "FAIL";
          d.shownDiff = d.diff;
          d.shownPts = d.pts;
          arenaLog.textContent = `[${d.targetTime.toFixed(1)}s] ${d.name} committed patch (${d.diff}) → cargo test ${d.verify} (${d.tests}) → ${d.pts.toFixed(1)} pts`;
        }
      });
      renderArenaRows();
      if (allDone) {
        clearInterval(arenaTimer);
        arenaLog.textContent = "CHEQUERED FLAG: claude wins P1 (96.4 pts, 18/18 tests). Press Enter in TUI to merge --no-ff, or Tab to inspect diffs.";
      }
    }, 100);
  });

  document.getElementById("arenaResetBtn").addEventListener("click", resetArena);
  resetArena();

  /* =========================================================================
     5. LIVE LAB 3: phantom DETERMINISTIC CLOSED-ENUM VOICE ROUTER
     ========================================================================= */
  const phantomInput = document.getElementById("phantomInput");
  const phantomOutput = document.getElementById("phantomOutput");

  function parsePhantomClause(raw) {
    const c = raw.trim().toLowerCase();
    if (!c) return null;

    // Negation safety refusal (mirrors phantom safety rule #5)
    if (/\b(don't|dont|do not|never|stop trying to|cancel)\b/.test(c)) {
      return { refused: "Negation detected — phantom refuses negated commands and never forwards them to an LLM." };
    }

    // Dim / undim
    if (/\b(undim|un-dim)\b/.test(c)) return { tool: "monitor_dim", args: { state: "off" }, plan: "send `dim off` to $XDG_RUNTIME_DIR/aurora-mon.sock" };
    if (/\bdim\b/.test(c)) return { tool: "monitor_dim", args: { state: "on" }, plan: "send `dim on` to $XDG_RUNTIME_DIR/aurora-mon.sock" };

    // Mute / unmute
    if (/\bunmute\b/.test(c)) return { tool: "monitor_mute", args: { state: "off" }, plan: "send `mute off` to monitor controller" };
    if (/\bmute\b/.test(c)) return { tool: "monitor_mute", args: { state: "on" }, plan: "send `mute on` to monitor controller" };

    // Volume delta or set
    const relVol = c.match(/(?:volume\s*)?(up|down|louder|quieter)(?:\s*by\s*(\d+)\s*db)?/);
    if (relVol && /\b(volume|louder|quieter|turn)\b/.test(c)) {
      const sign = relVol[1] === "up" || relVol[1] === "louder" ? 1 : -1;
      const step = Math.min(12, Math.max(1, Number(relVol[2] || 2)));
      return { tool: "volume_step", args: { delta_db: sign * step }, plan: `adjust monitor gain by ${sign > 0 ? "+" : ""}${sign * step} dB (clamped ±12 dB)` };
    }

    // Matrix
    if (/\bmono\b/.test(c)) return { tool: "monitor_mode", args: { mode: "mono" }, plan: "switch PipeWire audition matrix -> mono" };
    if (/\bstereo\b/.test(c)) return { tool: "monitor_mode", args: { mode: "stereo" }, plan: "switch PipeWire audition matrix -> stereo" };

    // Stop AI / GPU mode
    if (/\b(kill ollama|stop ai|free vram)\b/.test(c)) return { tool: "stop_ai", args: {}, plan: "run: aurora-ai stop (no shell)" };
    if (/\b(gaming mode|game mode)\b/.test(c)) return { tool: "gpu_mode", args: { profile: "game" }, plan: "run: gpu-budget game" };
    if (/\b(ai mode)\b/.test(c)) return { tool: "gpu_mode", args: { profile: "ai" }, plan: "run: gpu-budget ai" };

    // Media
    if (/\b(pause|stop music)\b/.test(c)) return { tool: "media", args: { action: "pause" }, plan: "media: pause (playerctl, else MPRIS busctl)" };
    if (/\b(resume|play)\b/.test(c)) return { tool: "media", args: { action: "play" }, plan: "media: play (playerctl, else MPRIS busctl)" };
    if (/\b(skip|next track|next song)\b/.test(c)) return { tool: "media", args: { action: "next" }, plan: "media: next track (MPRIS)" };

    // Workspace
    const ws = c.match(/\bworkspace\s+(\d{1,2})\b/);
    if (ws) return { tool: "workspace", args: { id: Number(ws[1]) }, plan: `hyprland IPC: dispatch workspace ${ws[1]}` };

    // Move window to monitor
    const mv = c.match(/\bmove\s+([a-z0-9_-]+)\s+to\s+(?:the\s+)?(left|right|center|main|portrait|landscape|next)\b/);
    if (mv) return { tool: "move_window_monitor", args: { app: mv[1], monitor: mv[2] }, plan: `hyprland IPC: focus "${mv[1]}" & movewindow mon:${mv[2]}` };

    // Caffeinate
    if (/\bstay awake\b/.test(c)) return { tool: "caffeinate", args: { state: "on" }, plan: "inhibit idle via omarchy-toggle-idle / systemd-inhibit" };
    if (/\ballow sleep\b/.test(c)) return { tool: "caffeinate", args: { state: "off" }, plan: "release idle inhibitor" };

    return { unknown: raw.trim() };
  }

  function runPhantomDryRun() {
    const phrase = phantomInput.value.trim();
    const t0 = performance.now();
    const clauses = phrase.split(/\s*(?:,|;|\band\b|\bthen\b)\s*/i).filter(Boolean);
    const results = clauses.map(parsePhantomClause);
    const elapsed = Math.max(0.08, performance.now() - t0);

    const refused = results.find((r) => r && r.refused);
    if (refused) {
      phantomOutput.innerHTML = `<span style="color:var(--accent-amber)">EXIT 2 · REFUSED (${elapsed.toFixed(2)} ms)</span>\n${refused.refused}\n<span style="color:var(--text-muted)">0 actions executed.</span>`;
      return;
    }

    const unknown = results.find((r) => r && r.unknown);
    if (unknown || results.length === 0) {
      phantomOutput.innerHTML = `<span style="color:var(--accent-red)">EXIT 2 · REJECTED ALL-OR-NOTHING (${elapsed.toFixed(2)} ms)</span>\nUnrecognised clause: "${unknown ? unknown.unknown : phrase}"\n<span style="color:var(--text-muted)">Closed PhantomAction enum blocks arbitrary commands and shell execution. Nothing ran.</span>`;
      return;
    }

    const lines = [
      `<span style="color:var(--accent-emerald)">DRY RUN: ${results.length} action(s) via fast router in ${elapsed.toFixed(2)} ms (exit 0)</span>`
    ];
    results.forEach((r, i) => {
      lines.push(`  ${i + 1}. [plan] ${r.plan}`);
      lines.push(`     <span style="color:var(--accent-cyan)">${JSON.stringify({ tool: r.tool, args: r.args })}</span>`);
    });
    phantomOutput.innerHTML = lines.join("\n");
  }

  document.getElementById("phantomRunBtn").addEventListener("click", runPhantomDryRun);
  phantomInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") runPhantomDryRun();
  });
  document.getElementById("phantomSamples").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-phrase]");
    if (!btn) return;
    phantomInput.value = btn.dataset.phrase;
    runPhantomDryRun();
  });
  runPhantomDryRun();

  /* =========================================================================
     6. LIVE LAB 4: sonar-room RBJ DIGITAL BIQUAD FREQUENCY RESPONSE SCOPE
     ========================================================================= */
  const sonarCanvas = document.getElementById("sonarCanvas");
  const sonarCtx = sonarCanvas.getContext("2d");
  const sonarProfileBtns = document.getElementById("sonarProfileBtns");
  const sonarMix = document.getElementById("sonarMix");
  const sonarMixVal = document.getElementById("sonarMixVal");
  const sonarMeta = document.getElementById("sonarMeta");
  const sonarCliEcho = document.getElementById("sonarCliEcho");
  const sonarBypassBtn = document.getElementById("sonarBypassBtn");

  const sonarState = {
    profileKey: "sennheiser-hd280pro",
    mix: 1.0,
    bypass: false
  };

  // Exact RBJ Audio EQ Cookbook biquad magnitude response at frequency f (Fs = 48000)
  function biquadMagDb(filter, freq, fs = 48000) {
    const A = Math.pow(10, filter.gain / 40);
    const w0 = (2 * Math.PI * filter.fc) / fs;
    const cosw0 = Math.cos(w0);
    const sinw0 = Math.sin(w0);
    const alpha = sinw0 / (2 * filter.q);
    let b0, b1, b2, a0, a1, a2;

    if (filter.type === "PK") {
      b0 = 1 + alpha * A;
      b1 = -2 * cosw0;
      b2 = 1 - alpha * A;
      a0 = 1 + alpha / A;
      a1 = -2 * cosw0;
      a2 = 1 - alpha / A;
    } else if (filter.type === "LSC") {
      const sq = 2 * Math.sqrt(A) * alpha;
      b0 = A * ((A + 1) - (A - 1) * cosw0 + sq);
      b1 = 2 * A * ((A - 1) - (A + 1) * cosw0);
      b2 = A * ((A + 1) - (A - 1) * cosw0 - sq);
      a0 = (A + 1) + (A - 1) * cosw0 + sq;
      a1 = -2 * ((A - 1) + (A + 1) * cosw0);
      a2 = (A + 1) + (A - 1) * cosw0 - sq;
    } else {
      const sq = 2 * Math.sqrt(A) * alpha;
      b0 = A * ((A + 1) + (A - 1) * cosw0 + sq);
      b1 = -2 * A * ((A - 1) + (A + 1) * cosw0);
      b2 = A * ((A + 1) + (A - 1) * cosw0 - sq);
      a0 = (A + 1) - (A - 1) * cosw0 + sq;
      a1 = 2 * ((A - 1) - (A + 1) * cosw0);
      a2 = (A + 1) - (A - 1) * cosw0 - sq;
    }

    const w = (2 * Math.PI * freq) / fs;
    const cos1 = Math.cos(w);
    const cos2 = Math.cos(2 * w);
    const sin1 = Math.sin(w);
    const sin2 = Math.sin(2 * w);

    const numR = b0 + b1 * cos1 + b2 * cos2;
    const numI = -(b1 * sin1 + b2 * sin2);
    const denR = a0 + a1 * cos1 + a2 * cos2;
    const denI = -(a1 * sin1 + a2 * sin2);

    const mag = Math.sqrt((numR * numR + numI * numI) / (denR * denR + denI * denI));
    return 20 * Math.log10(Math.max(1e-6, mag));
  }

  function renderSonarButtons() {
    sonarProfileBtns.innerHTML = Object.keys(sonarProfiles)
      .map(
        (key) =>
          `<button type="button" class="chip-btn ${key === sonarState.profileKey ? "active" : ""}" data-profile="${key}">${key}</button>`
      )
      .join("");
  }

  function drawSonarCurve() {
    const profile = sonarProfiles[sonarState.profileKey];
    const w = sonarCanvas.width;
    const h = sonarCanvas.height;
    const padL = 42;
    const padR = 14;
    const padT = 18;
    const padB = 28;
    const plotW = w - padL - padR;
    const plotH = h - padT - padB;

    sonarCtx.fillStyle = "#05070a";
    sonarCtx.fillRect(0, 0, w, h);

    const minF = 20;
    const maxF = 20000;
    const logMin = Math.log10(minF);
    const logMax = Math.log10(maxF);
    const xForF = (f) => padL + ((Math.log10(f) - logMin) / (logMax - logMin)) * plotW;
    const yForDb = (db) => padT + ((12 - db) / 24) * plotH;

    // Horizontal dB grid
    sonarCtx.font = "10px 'JetBrains Mono', monospace";
    [-12, -6, 0, 6, 12].forEach((db) => {
      const y = yForDb(db);
      sonarCtx.strokeStyle = db === 0 ? "rgba(255,255,255,0.22)" : db === 6 ? "rgba(245,158,11,0.35)" : "rgba(255,255,255,0.06)";
      sonarCtx.setLineDash(db === 6 ? [4, 4] : []);
      sonarCtx.beginPath();
      sonarCtx.moveTo(padL, y);
      sonarCtx.lineTo(w - padR, y);
      sonarCtx.stroke();
      sonarCtx.setLineDash([]);
      sonarCtx.fillStyle = db === 6 ? "#f59e0b" : "#64748b";
      sonarCtx.fillText(`${db > 0 ? "+" : ""}${db}`, 6, y + 3);
    });

    // Vertical log frequency grid
    [20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000].forEach((f) => {
      const x = xForF(f);
      sonarCtx.strokeStyle = "rgba(255,255,255,0.06)";
      sonarCtx.beginPath();
      sonarCtx.moveTo(x, padT);
      sonarCtx.lineTo(x, h - padB);
      sonarCtx.stroke();
      sonarCtx.fillStyle = "#64748b";
      const lbl = f >= 1000 ? `${f / 1000}k` : `${f}`;
      sonarCtx.fillText(lbl, x - 9, h - 8);
    });

    // Compute curve
    const pts = [];
    for (let i = 0; i <= 220; i++) {
      const f = Math.pow(10, logMin + (i / 220) * (logMax - logMin));
      let db = 0;
      if (!sonarState.bypass) {
        for (const flt of profile.filters) db += biquadMagDb(flt, f);
        db = Math.min(6.0, db) * sonarState.mix;
      }
      pts.push([xForF(f), yForDb(db)]);
    }

    // Area fill under curve to 0 dB
    sonarCtx.beginPath();
    sonarCtx.moveTo(pts[0][0], yForDb(0));
    pts.forEach(([x, y]) => sonarCtx.lineTo(x, y));
    sonarCtx.lineTo(pts[pts.length - 1][0], yForDb(0));
    sonarCtx.closePath();
    sonarCtx.fillStyle = sonarState.bypass ? "rgba(148,163,184,0.08)" : "rgba(245,158,11,0.14)";
    sonarCtx.fill();

    // Main curve stroke
    sonarCtx.beginPath();
    pts.forEach(([x, y], i) => (i === 0 ? sonarCtx.moveTo(x, y) : sonarCtx.lineTo(x, y)));
    sonarCtx.strokeStyle = sonarState.bypass ? "#64748b" : "#f59e0b";
    sonarCtx.lineWidth = 2.2;
    sonarCtx.stroke();

    // Filter center frequency nodes
    if (!sonarState.bypass) {
      profile.filters.forEach((flt) => {
        const x = xForF(flt.fc);
        let db = 0;
        for (const f2 of profile.filters) db += biquadMagDb(f2, flt.fc);
        db = Math.min(6.0, db) * sonarState.mix;
        const y = yForDb(db);
        sonarCtx.beginPath();
        sonarCtx.arc(x, y, 3.2, 0, Math.PI * 2);
        sonarCtx.fillStyle = "#22d3ee";
        sonarCtx.fill();
      });
    }

    sonarMeta.innerHTML = `
      <div style="color:#fff;font-weight:600;margin-bottom:4px;">${profile.name}</div>
      <div>${profile.source}</div>
      <div style="margin-top:6px;color:var(--accent-cyan);">
        ${profile.filters.length} parametric bands · Preamp ${profile.preamp.toFixed(1)} dB · 16,384-tap min-phase FIR
      </div>`;
  }

  sonarProfileBtns.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-profile]");
    if (!btn) return;
    sonarState.profileKey = btn.dataset.profile;
    renderSonarButtons();
    sonarCliEcho.textContent = `$ sonar-room profile set ${sonarState.profileKey}`;
    drawSonarCurve();
  });

  sonarMix.addEventListener("input", () => {
    sonarState.mix = Number(sonarMix.value) / 100;
    sonarMixVal.textContent = `${sonarMix.value}%`;
    sonarCliEcho.textContent = `$ sonar-room mix ${sonarMix.value}`;
    drawSonarCurve();
  });

  sonarBypassBtn.addEventListener("click", () => {
    sonarState.bypass = !sonarState.bypass;
    sonarBypassBtn.textContent = `Bypass: ${sonarState.bypass ? "ON" : "OFF"}`;
    sonarCliEcho.textContent = `$ sonar-room bypass ${sonarState.bypass ? "on" : "off"}`;
    drawSonarCurve();
  });

  renderSonarButtons();
  drawSonarCurve();

  /* =========================================================================
     7. 10-INSTRUMENT RACK + FILTERING + SLIDE-OVER SPEC DRAWER
     ========================================================================= */
  const domainFiltersEl = document.getElementById("domainFilters");
  const rackGridEl = document.getElementById("rackGrid");
  const toolSearchEl = document.getElementById("toolSearch");
  let activeDomain = "all";

  function renderDomainFilters() {
    domainFiltersEl.innerHTML = domains
      .map(
        (d) =>
          `<button type="button" class="filter-tab ${d.id === activeDomain ? "active" : ""}" data-domain="${d.id}">${d.label}</button>`
      )
      .join("");
  }

  function renderRack() {
    const q = toolSearchEl.value.trim().toLowerCase();
    const filtered = tools.filter((t) => {
      const domOk = activeDomain === "all" || t.domain === activeDomain;
      if (!domOk) return false;
      if (!q) return true;
      const hay = `${t.name} ${t.tagline} ${t.summary} ${t.tags.join(" ")} ${t.quickCmd}`.toLowerCase();
      return hay.includes(q);
    });

    if (filtered.length === 0) {
      rackGridEl.innerHTML = `<div class="rack-panel" style="grid-column:1/-1;padding:32px;text-align:center;color:var(--text-muted);" class="mono">No instruments match "${q}".</div>`;
      return;
    }

    rackGridEl.innerHTML = filtered
      .map(
        (t) => `
      <article class="tool-card" style="--card-accent:${t.accent}">
        <div class="tool-card-top">
          <div class="tool-id-group">
            <span class="tool-num">${t.num}</span>
            <h3 class="tool-name">${t.name}</h3>
          </div>
          <span class="tool-badge ${t.status === "experimental" ? "exp" : ""}">
            ${t.status === "experimental" ? "experimental" : t.domainLabel}
          </span>
        </div>

        <p class="tool-tagline">${t.tagline}</p>

        <div class="tool-cmd">
          <code>$ ${t.quickCmd}</code>
          <button type="button" class="copy-btn" data-copy="${t.quickCmd.replace(/"/g, "&quot;")}">Copy</button>
        </div>

        <div class="tool-tags">
          ${t.tags.map((tag) => `<span class="tool-tag">${tag}</span>`).join("")}
        </div>

        <div class="tool-card-foot">
          <span>${t.rustLoc.toLocaleString()} Rust LOC · ${t.tests} tests</span>
          <button type="button" class="inspect-link" data-inspect="${t.id}">Inspect Spec Sheet →</button>
        </div>
      </article>`
      )
      .join("");
  }

  domainFiltersEl.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-domain]");
    if (!btn) return;
    activeDomain = btn.dataset.domain;
    renderDomainFilters();
    renderRack();
  });

  toolSearchEl.addEventListener("input", renderRack);
  renderDomainFilters();
  renderRack();

  // Slide-over drawer
  const drawer = document.getElementById("specDrawer");
  const drawerBackdrop = document.getElementById("drawerBackdrop");
  const drawerTitle = document.getElementById("drawerTitle");
  const drawerSubtitle = document.getElementById("drawerSubtitle");
  const drawerBody = document.getElementById("drawerBody");

  function openInspector(toolId) {
    const t = tools.find((x) => x.id === toolId);
    if (!t) return;
    drawerSubtitle.textContent = `UNIT ${t.num} · ${t.domainLabel.toUpperCase()} · ${t.binary}`;
    drawerTitle.textContent = t.name;
    drawerBody.innerHTML = `
      <p style="margin:0 0 18px;color:var(--text-secondary);font-size:14.5px;line-height:1.65;">${t.summary}</p>

      <div class="spec-strip" style="grid-template-columns:repeat(3,1fr);margin-bottom:22px;">
        ${t.metrics
          .map((m) => `<div class="spec-cell"><span class="spec-val" style="font-size:13.5px">${m.v}</span><span class="spec-lbl">${m.k}</span></div>`)
          .join("")}
      </div>

      <div class="drawer-section">
        <h4>Install This Instrument</h4>
        <div class="install-bar" style="margin-bottom:0;">
          <code><span class="prompt">$</span>./install.sh ${t.id}</code>
          <button type="button" class="copy-btn" data-copy="./install.sh ${t.id}">Copy</button>
        </div>
      </div>

      <div class="drawer-section">
        <h4>Key Commands</h4>
        ${t.commands.map((c) => `<div class="cmd-row"><code>$ ${c.cmd}</code><span>${c.desc}</span></div>`).join("")}
      </div>

      <div class="drawer-section">
        <h4>Architecture Notes</h4>
        <ul class="drawer-list">${t.architecture.map((a) => `<li>${a}</li>`).join("")}</ul>
      </div>

      <div class="drawer-section">
        <h4>Safety &amp; Status</h4>
        <p style="margin:0;padding:12px;background:var(--bg-well);border:1px solid var(--border-hair);border-radius:4px;font-size:13px;color:var(--text-secondary);">${t.safety}</p>
      </div>

      <div class="drawer-section">
        <h4>Arch Packages</h4>
        <div class="tool-tags" style="margin-bottom:0;">
          <span class="tool-tag">rust</span>
          ${t.archDeps.map((d) => `<span class="tool-tag">${d}</span>`).join("")}
        </div>
      </div>

      <div style="display:flex;gap:10px;padding-top:10px;border-top:1px solid var(--border-hair);">
        <a class="btn btn-primary" href="${repoUrl}/tree/main/tools/${t.id}" target="_blank" rel="noopener">View Source on GitHub ↗</a>
        <a class="btn" href="${repoUrl}/blob/main/tools/${t.id}/README.md" target="_blank" rel="noopener">Read Full README</a>
      </div>
    `;
    drawer.classList.add("open");
    drawerBackdrop.classList.add("open");
    drawerBackdrop.setAttribute("aria-hidden", "false");
  }

  function closeInspector() {
    drawer.classList.remove("open");
    drawerBackdrop.classList.remove("open");
    drawerBackdrop.setAttribute("aria-hidden", "true");
  }

  document.addEventListener("click", (e) => {
    const trigger = e.target.closest("[data-inspect]");
    if (trigger) openInspector(trigger.dataset.inspect);
  });
  document.getElementById("closeDrawer").addEventListener("click", closeInspector);
  drawerBackdrop.addEventListener("click", closeInspector);

  /* =========================================================================
     8. SELECTIVE INSTALLER BUILDER
     ========================================================================= */
  const installerChecklist = document.getElementById("installerChecklist");
  const installerCount = document.getElementById("installerCount");
  const pacmanOutput = document.getElementById("pacmanOutput");
  const installOutput = document.getElementById("installOutput");
  const copyPacmanBtn = document.getElementById("copyPacmanBtn");
  const copyInstallBtn = document.getElementById("copyInstallBtn");

  const kits = {
    all: tools.map((t) => t.id),
    ai: ["swarm-arena", "hivemind", "phantom", "timewarp"],
    audio: ["stemwire", "sonar-room", "prism-desk"],
    desktop: ["prism-desk", "ghost-display", "phantom", "timewarp", "airbeam"]
  };

  let selectedTools = new Set(kits.all);

  function renderInstaller() {
    installerChecklist.innerHTML = tools
      .map((t) => {
        const checked = selectedTools.has(t.id);
        return `
          <label class="check-pill ${checked ? "checked" : ""}">
            <input type="checkbox" data-pick="${t.id}" ${checked ? "checked" : ""} />
            <span>${t.name}</span>
          </label>`;
      })
      .join("");

    const list = tools.filter((t) => selectedTools.has(t.id));
    installerCount.textContent = `${list.length} selected`;

    const pkgs = new Set(["rust", "git"]);
    list.forEach((t) => t.archDeps.forEach((d) => pkgs.add(d)));

    const pacmanCmd = list.length
      ? `sudo pacman -S --needed ${Array.from(pkgs).join(" ")}`
      : "# Select at least one instrument on the left";

    const installTarget =
      list.length === tools.length
        ? "all"
        : list.length
          ? list.map((t) => t.id).join(" ")
          : "";

    const installCmd = installTarget
      ? `git clone ${repoUrl}.git\ncd omarchy-rack\n./install.sh ${installTarget}`
      : "# Select at least one instrument on the left";

    pacmanOutput.textContent = pacmanCmd;
    installOutput.textContent = installCmd;
  }

  installerChecklist.addEventListener("change", (e) => {
    const cb = e.target.closest("[data-pick]");
    if (!cb) return;
    if (cb.checked) selectedTools.add(cb.dataset.pick);
    else selectedTools.delete(cb.dataset.pick);
    document.querySelectorAll("#installerPresets .chip-btn").forEach((b) => b.classList.remove("active"));
    renderInstaller();
  });

  document.getElementById("installerPresets").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-kit]");
    if (!btn) return;
    document.querySelectorAll("#installerPresets .chip-btn").forEach((b) => b.classList.remove("active"));
    btn.classList.add("active");
    selectedTools = new Set(kits[btn.dataset.kit]);
    renderInstaller();
  });

  copyPacmanBtn.addEventListener("click", () => copyText(pacmanOutput.textContent, copyPacmanBtn));
  copyInstallBtn.addEventListener("click", () => copyText(installOutput.textContent, copyInstallBtn));
  renderInstaller();

  /* =========================================================================
     9. KEYBOARD COMMAND PALETTE (⌘K or /)
     ========================================================================= */
  const cmdkBackdrop = document.getElementById("cmdkBackdrop");
  const cmdkInput = document.getElementById("cmdkInput");
  const cmdkResults = document.getElementById("cmdkResults");
  let cmdkItems = [];
  let cmdkSelected = 0;

  const paletteEntries = [
    ...tools.map((t) => ({
      title: t.name,
      meta: `Spec · ${t.domainLabel}`,
      action: () => openInspector(t.id)
    })),
    { title: "Lab: stemwire 4-stem mixer", meta: "Live Demo", action: () => { activateLab("stemwire"); location.hash = "#lab"; } },
    { title: "Lab: swarm-arena F1 pit wall", meta: "Live Demo", action: () => { activateLab("swarm-arena"); location.hash = "#lab"; } },
    { title: "Lab: phantom voice router", meta: "Live Demo", action: () => { activateLab("phantom"); location.hash = "#lab"; } },
    { title: "Lab: sonar-room EQ oscilloscope", meta: "Live Demo", action: () => { activateLab("sonar-room"); location.hash = "#lab"; } },
    { title: "Jump to Selective Installer", meta: "Section", action: () => (location.hash = "#install") }
  ];

  function renderCmdk() {
    const q = cmdkInput.value.trim().toLowerCase();
    cmdkItems = paletteEntries.filter((x) => `${x.title} ${x.meta}`.toLowerCase().includes(q));
    cmdkSelected = Math.min(cmdkSelected, Math.max(0, cmdkItems.length - 1));
    cmdkResults.innerHTML = cmdkItems
      .map(
        (item, idx) => `
        <button type="button" class="cmdk-item ${idx === cmdkSelected ? "selected" : ""}" data-cmdk-idx="${idx}">
          <span class="cmdk-item-title">${item.title}</span>
          <span class="cmdk-item-meta">${item.meta}</span>
        </button>`
      )
      .join("");
  }

  function openCmdk() {
    cmdkBackdrop.classList.add("open");
    cmdkBackdrop.setAttribute("aria-hidden", "false");
    cmdkInput.value = "";
    cmdkSelected = 0;
    renderCmdk();
    setTimeout(() => cmdkInput.focus(), 10);
  }

  function closeCmdk() {
    cmdkBackdrop.classList.remove("open");
    cmdkBackdrop.setAttribute("aria-hidden", "true");
  }

  document.getElementById("openCmdk").addEventListener("click", openCmdk);
  cmdkBackdrop.addEventListener("click", (e) => {
    if (e.target === cmdkBackdrop) closeCmdk();
  });
  cmdkInput.addEventListener("input", () => {
    cmdkSelected = 0;
    renderCmdk();
  });
  cmdkResults.addEventListener("click", (e) => {
    const btn = e.target.closest("[data-cmdk-idx]");
    if (!btn) return;
    const entry = cmdkItems[Number(btn.dataset.cmdkIdx)];
    closeCmdk();
    if (entry) entry.action();
  });

  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      if (cmdkBackdrop.classList.contains("open")) closeCmdk();
      else openCmdk();
      return;
    }
    if (e.key === "/" && !["INPUT", "TEXTAREA"].includes(document.activeElement.tagName)) {
      e.preventDefault();
      openCmdk();
      return;
    }
    if (e.key === "Escape") {
      closeCmdk();
      closeInspector();
      return;
    }
    if (cmdkBackdrop.classList.contains("open")) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        cmdkSelected = (cmdkSelected + 1) % Math.max(1, cmdkItems.length);
        renderCmdk();
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        cmdkSelected = (cmdkSelected - 1 + Math.max(1, cmdkItems.length)) % Math.max(1, cmdkItems.length);
        renderCmdk();
      } else if (e.key === "Enter" && cmdkItems[cmdkSelected]) {
        e.preventDefault();
        const entry = cmdkItems[cmdkSelected];
        closeCmdk();
        entry.action();
      }
    }
  });
})();
