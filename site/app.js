// Skein map: mesh nodes (Skein + Meshtastic) and the zones where you can receive them, coloured by the antenna you need.
const map = L.map("map", { preferCanvas: true }).setView([46.6, 2.5], 6);
L.tileLayer("https://tile.openstreetmap.org/{z}/{x}/{y}.png", { maxZoom: 18, attribution: "© OpenStreetMap" }).addTo(map);

const $ = id => document.getElementById(id);
const ZOOM = 9, TILE = 512; // terrain tiles (Mapterhorn, Terrarium encoding): about 100 m per pixel at France's latitude
const CELL = 300, STEP = 200, RAY = 0.4; // zone grid cell (m), terrain sample spacing (m), angle between radials (deg)
const MAX_CELLS = 700 * 700, MAX_NODES = 60;
const ROUTER_ROLES = new Set(["ROUTER", "ROUTER_LATE", "ROUTER_CLIENT", "REPEATER"]);
// Default power (EIRP) and sensitivity per band. 868 MHz: Meshtastic's EU band (869.4–869.65 MHz) allows 27 dBm ERP and
// typical boards send ~22 dBm; LoRa sensitivity comes from the chosen preset (LongFast by default).
const PRESETS = { 868: { eirp: 22, sens: -131 }, 433: { eirp: 12, sens: -131 }, 2400: { eirp: 10, sens: -95 }, 5500: { eirp: 30, sens: -80 } };
const LORA = f => f === 868 || f === 433;

const tileCache = new Map(), tileData = new Map();
// Read (one argument) or write (two) a value kept in this browser. Storage can be missing or blocked: then nothing is kept.
const store = (k, v) => { try { if (v === undefined) return JSON.parse(localStorage.getItem(k)); localStorage.setItem(k, JSON.stringify(v)); } catch (e) {} };
let linking = false, linkA = null, linkLayer = L.layerGroup().addTo(map), skeinNodes = [], meshNodes = [], masts = null, zoneLayer = null, grid = null, selectedMarker = null, adding = false;
const layers = { skein: L.layerGroup().addTo(map), mesh: L.layerGroup().addTo(map), masts: L.layerGroup() };

// ── Terrain ──────────────────────────────────────────────────────────────────
const tileXY = (lat, lon, z) => {
  const n = 2 ** z, rad = (lat * Math.PI) / 180;
  return [((lon + 180) / 360) * n, ((1 - Math.log(Math.tan(rad) + 1 / Math.cos(rad)) / Math.PI) / 2) * n];
};
function loadTile(x, y) {
  const key = `${x}/${y}`;
  if (!tileCache.has(key)) {
    tileCache.set(key, new Promise(res => {
      const img = new Image();
      img.crossOrigin = "anonymous";
      img.onload = () => {
        const c = document.createElement("canvas");
        c.width = c.height = TILE;
        const ctx = c.getContext("2d", { willReadFrequently: true });
        ctx.drawImage(img, 0, 0);
        tileData.set(key, ctx.getImageData(0, 0, TILE, TILE).data);
        res();
      };
      img.onerror = () => res();
      img.src = `https://tiles.mapterhorn.com/${ZOOM}/${x}/${y}.webp`;
    }));
  }
  return tileCache.get(key);
}
async function prefetch(lat, lon, radiusKm) {
  const dLat = radiusKm / 111, dLon = radiusKm / (111 * Math.cos((lat * Math.PI) / 180));
  const [x0, y1] = tileXY(lat - dLat, lon - dLon, ZOOM), [x1, y0] = tileXY(lat + dLat, lon + dLon, ZOOM);
  const jobs = [];
  for (let x = Math.floor(x0); x <= Math.floor(x1); x++) for (let y = Math.floor(y0); y <= Math.floor(y1); y++) jobs.push(loadTile(x, y));
  await Promise.all(jobs);
}
// Elevation in metres once the tiles are prefetched (0 where a tile is missing, e.g. at sea).
function elevation(lat, lon) {
  const [fx, fy] = tileXY(lat, lon, ZOOM), tx = Math.floor(fx), ty = Math.floor(fy);
  const p = tileData.get(`${tx}/${ty}`);
  if (!p) return 0;
  const i = (Math.floor((fy - ty) * TILE) * TILE + Math.floor((fx - tx) * TILE)) * 4;
  return p[i] * 256 + p[i + 1] + p[i + 2] / 256 - 32768;
}

// ── Parameters ───────────────────────────────────────────────────────────────
const params = () => ({
  f: Number($("freq").value), eirp: Number($("eirp").value), sens: Number($("sens").value),
  nodeGain: Number($("ngain").value), rxg: Number($("rxg").value), rxH: Number($("rxh").value), maxKm: Number($("maxkm").value), txH: Number($("txh").value),
});
// A node's antenna gain at frequency f (null if unknown), and its EIRP on that band (null = it does not transmit there).
const antGain = (n, f) => (n.antenna ? Prop.antennaGain(n.antenna.type, n.antenna.size, f) : null);
// `bearing` (degrees) makes the gain depend on where a directional antenna points; omit it for the peak gain.
function nodeEirp(n, p, bearing = null) {
  if (!n.signals) return p.eirp; // Meshtastic nodes and bare points: use the panel value
  const s = n.signals.find(x => x.mhz === p.f);
  if (!s) return null;
  return s.dbm + (n.antenna ? (bearing === null ? antGain(n, p.f) : Prop.gainToward(n.antenna, p.f, bearing)) : 0);
}
const antGainToward = (n, f, bearing) => (n.antenna ? Prop.gainToward(n.antenna, f, bearing) : null);
// EIRP of each end toward the other, and the receive gain of each end toward the other (directional antennas included).
function hopGains(a, b, f, p) {
  const q = { ...p, f }, ab = Prop.bearing(a.lat, a.lon, b.lat, b.lon), ba = (ab + 180) % 360;
  return { eA: nodeEirp(a, q, ab) ?? p.eirp, eB: nodeEirp(b, q, ba) ?? p.eirp, gA: antGainToward(a, f, ab) ?? p.nodeGain, gB: antGainToward(b, f, ba) ?? p.nodeGain };
}
const BANDS = [868, 433, 2400, 5500];
const bandName = f => (f === 5500 ? "5 GHz" : f === 2400 ? "2.4 GHz" : f + " MHz");
// Messages show on top of the map, so they are seen on a phone too. Click one to hide it.
const status = t => { $("status").textContent = t || ""; $("toast").classList.toggle("show", !!t); };
$("toast").onclick = e => { if (e.target !== $("cancel")) status(""); };
const tick = () => new Promise(r => setTimeout(r, 0));
// One long computation at a time, with a Stop button.
let job = null;
function startJob() {
  if (job) job.cancelled = true;
  job = { cancelled: false };
  $("cancel").hidden = false;
  return job;
}
function endJob(j) {
  if (job === j) { job = null; $("cancel").hidden = true; }
}
$("cancel").onclick = () => { if (job) job.cancelled = true; };
// Sensitivity for band f: the panel value on the selected band, the chosen LoRa preset on the other LoRa band.
const currentPreset = () => Prop.LORA_PRESETS.find(q => q.key === $("preset").value) || Prop.LORA_PRESETS[2];
const sensFor = (f, p) => (f === p.f ? p.sens : LORA(f) ? currentPreset().sens : PRESETS[f]?.sens ?? p.sens);
const kbps = q => `${(Prop.loraBitrate(q) / 1000).toFixed(2)} kb/s`;
function showTab(name) {
  for (const b of document.querySelectorAll(".tabs button")) b.setAttribute("aria-selected", b.dataset.tab === name);
  for (const s of document.querySelectorAll(".tab")) s.hidden = s.id !== "tab-" + name;
  store("skein_tab", name);
}
for (const b of document.querySelectorAll(".tabs button")) b.onclick = () => showTab(b.dataset.tab);

// ── Zones: for every grid cell, the smallest antenna gain that still hears one of the nodes ──
async function computeZones(nodes, p) {
  const all = nodes.length;
  nodes = nodes.filter(n => nodeEirp(n, p) !== null);
  if (!nodes.length) return status(all ? `Those nodes do not transmit on ${bandName(p.f)}: change the band or add that signal.` : "No node to compute: turn a layer on and zoom on an area with nodes.");
  const crs = map.options.crs, sec = lat => 1 / Math.cos((lat * Math.PI) / 180);
  const lat0 = nodes.reduce((s, n) => s + n.lat, 0) / nodes.length, cellP = CELL * sec(lat0), reach = p.maxKm * 1000 * sec(lat0);
  const pts = nodes.map(n => crs.project(L.latLng(n.lat, n.lon)));
  const x0 = Math.min(...pts.map(q => q.x)) - reach, x1 = Math.max(...pts.map(q => q.x)) + reach;
  const y0 = Math.min(...pts.map(q => q.y)) - reach, y1 = Math.max(...pts.map(q => q.y)) + reach;
  const W = Math.ceil((x1 - x0) / cellP), H = Math.ceil((y1 - y0) / cellP);
  if (W * H > MAX_CELLS) return status(`Area too large (${W}×${H} cells): zoom in or reduce the max distance.`);
  const base = new Float32Array(W * H).fill(-Infinity), rays = [], stock = []; // base = best margin (dB) with a 0 dBi receiving antenna
  const j = startJob();
  for (let k = 0; k < nodes.length; k++) {
    const n = nodes[k];
    status(`Computing zones… node ${k + 1}/${nodes.length}`);
    await prefetch(n.lat, n.lon, p.maxKm);
    await tick();
    if (j.cancelled) { endJob(j); return status("Stopped."); }
    const steps = Math.round((p.maxKm * 1000) / STEP), prof = new Float32Array(steps + 1), at = new Array(steps + 1);
    for (let b = 0, r = 0; b < 360; b += RAY, r++) {
      if (r % 60 === 59) {
        await tick();
        if (j.cancelled) { endJob(j); return status("Stopped."); }
      }
      for (let i = 0; i <= steps; i++) {
        at[i] = Prop.destination(n.lat, n.lon, b, (i * STEP) / 1000);
        prof[i] = elevation(at[i][0], at[i][1]);
      }
      const loss = Prop.lossProfile(prof, STEP, p.f, n.h || p.txH, p.rxH), eirp = nodeEirp(n, p, b); // a directional antenna radiates less off its axis
      let reach = 0, reachStock = 0;
      for (let i = 1; i <= steps; i++) {
        const m = eirp - loss[i] - p.sens;
        if (m >= -2.15) reachStock = i; // farthest point heard with the stock antenna
        if (m >= -30) reach = i; // farthest point that some antenna up to 30 dBi still hears
        const q = crs.project(L.latLng(at[i][0], at[i][1]));
        const cx = Math.floor((q.x - x0) / cellP), cy = Math.floor((q.y - y0) / cellP);
        if (cx >= 0 && cx < W && cy >= 0 && cy < H && m > base[cy * W + cx]) base[cy * W + cx] = m;
      }
      rays.push((reach * STEP) / 1000); stock.push((reachStock * STEP) / 1000);
    }
  }
  endJob(j);
  grid = { base, W, H, x0, y0, cellP, crs, f: p.f, nodes: nodes.length, rays, stock, maxKm: p.maxKm };
  paintZones();
  status(`Zones from ${nodes.length} node${nodes.length > 1 ? "s" : ""}. Click anywhere to read the signal there.`);
}

// Colour the grid: by the antenna you need, or by how good the signal is with your receiving antenna.
function paintZones() {
  if (!grid) return;
  const { base, W, H, x0, y0, cellP, crs, rays, stock } = grid, quality = $("colorby").value === "quality", rxg = Number($("rxg").value);
  const classes = quality ? Prop.QUALITY_CLASSES : Prop.GAIN_CLASSES;
  const cls = m => (quality ? Prop.qualityClass(m + rxg) : Prop.gainClass(Math.max(0, -m)));
  const cv = document.createElement("canvas");
  cv.width = W; cv.height = H;
  const ctx = cv.getContext("2d"), img = ctx.createImageData(W, H);
  const rgb = classes.map(c => [1, 3, 5].map(i => parseInt(c.color.slice(i, i + 2), 16)));
  const count = new Array(rgb.length).fill(0);
  for (let cy = 0; cy < H; cy++) for (let cx = 0; cx < W; cx++) {
    const c = cls(base[cy * W + cx]);
    if (c < 0) continue;
    count[c]++;
    img.data.set([...rgb[c], 150], ((H - 1 - cy) * W + cx) * 4);
  }
  ctx.putImageData(img, 0, 0);
  const sw = crs.unproject(L.point(x0, y0)), ne = crs.unproject(L.point(x0 + W * cellP, y0 + H * cellP));
  if (zoneLayer) map.removeLayer(zoneLayer);
  zoneLayer = L.imageOverlay(cv.toDataURL(), L.latLngBounds(sw, ne), { opacity: 1, interactive: false }).addTo(map);
  const km2 = count.map(n => (n * CELL * CELL) / 1e6);
  $("zonestats").innerHTML = classes.map((c, i) => `<tr><td><i style="background:${c.color}"></i>${c.label}</td><td>${Math.round(km2[i]).toLocaleString("en")} km²</td></tr>`).join("");
  const total = km2.reduce((x, y) => x + y, 0), avg = a => a.reduce((x, y) => x + y, 0) / a.length;
  $("zonesize").innerHTML = `<b>Zone size</b>: ${Math.round(total).toLocaleString("en")} km² ${quality ? `heard with a ${rxg} dBi antenna` : "covered"}` + (grid.nodes > 1 ? ` by ${grid.nodes} nodes` : "") +
    `<br>Stock antenna: up to <b>${Math.max(...stock).toFixed(1)} km</b> from a node (average ${avg(stock).toFixed(1)} km)` +
    `<br>With a 30 dBi antenna: up to ${Math.max(...rays).toFixed(1)} km${Math.max(...rays) >= grid.maxKm - 0.3 ? ` (limit of “Max distance”: ${grid.maxKm} km)` : ""}`;
  legend(grid.f);
}

function legend(f) {
  $("legendtitle").textContent = $("colorby").value === "quality" ? "Signal quality" : "Antenna needed";
  if ($("colorby").value === "quality") {
    $("legend").innerHTML = Prop.QUALITY_CLASSES.map(c => `<div><i style="background:${c.color}"></i><b>${c.label}</b><small>${c.range}</small></div>`).join("");
    return;
  }
  $("legend").innerHTML = Prop.GAIN_CLASSES.map(c => {
    const a = Prop.antennaSize(c.max, f), cm = m => (m < 1 ? `${Math.round(m * 100)} cm` : `${m.toFixed(1)} m`);
    const size = c.max <= 2.15 ? `${cm(a.dipole)} dipole` : c.max <= 6 ? `~${cm(a.dipole * 3)} omni` : c.max <= 15 ? `Yagi ${a.yagiElements} el., ${cm(a.yagiBoom)}` : `dish ${cm(a.dishDiameter)}`;
    return `<div><i style="background:${c.color}"></i><b>≤ ${c.max} dBi</b> ${c.label}<small>${size}</small></div>`;
  }).join("");
}

// ── Nodes ────────────────────────────────────────────────────────────────────
// Antenna icon: a mast with radio waves.
const antennaSvg = (c, s) => `<svg viewBox="0 0 24 24" width="${s}" height="${s}"><circle cx="12" cy="9" r="2.3" fill="${c}"/><path d="M12 11.5V22M8 22h8M7.6 5.6a6 6 0 0 0 0 6.8M16.4 5.6a6 6 0 0 1 0 6.8M4.9 3a10 10 0 0 0 0 12M19.1 3a10 10 0 0 1 0 12" stroke="${c}" stroke-width="1.9" fill="none" stroke-linecap="round"/></svg>`;
const nodeIcon = (color, s) => L.divIcon({ className: "ant", html: antennaSvg(color, s), iconSize: [s, s], iconAnchor: [s / 2, s * 0.92] });
function visibleNodes() {
  const mode = $("zonesrc").value, b = map.getBounds(), inView = n => b.contains([n.lat, n.lon]);
  const skein = skeinNodes.filter(inView), mesh = meshNodes.filter(inView);
  const routers = mesh.filter(n => ROUTER_ROLES.has(n.role));
  const pick = { skein, routers, mesh, all: [...skein, ...mesh] }[mode];
  return [...pick].sort((a, b) => ROUTER_ROLES.has(b.role) - ROUTER_ROLES.has(a.role)).slice(0, MAX_NODES);
}
function nodeDetails(n) {
  const sig = (n.signals || []).map(x => `${bandName(x.mhz)} ${x.dbm} dBm`).join(", ");
  const ant = n.antenna ? `${Prop.ANTENNAS[n.antenna.type].label}${n.antenna.type === "dipole" ? "" : " " + fmtM(n.antenna.size)}${Prop.ANTENNAS[n.antenna.type].directional ? `, pointing ${n.antenna.azimuth || 0}°, tilt ${n.antenna.tilt || 0}°` : ""} (${(n.signals || [{ mhz: 868 }]).map(x => `${antGain(n, x.mhz).toFixed(1)} dBi at ${bandName(x.mhz)}`).join(", ")})` : "";
  return `<b>${n.kind === "skein" ? "Skein node" : "Meshtastic node"}</b><br>${n.role || ""}${n.hw ? " · " + n.hw : ""}<br>${n.lat.toFixed(4)}, ${n.lon.toFixed(4)}${n.h ? ` · ${n.h} m high` : ""}` +
    (ant ? `<br>Antenna: ${ant}` : "") + (sig ? `<br>Signals: ${sig}` : "") + (n.local && n.antenna && Prop.ANTENNAS[n.antenna.type].directional ? `<div class="aim"><label>Direction ° <input id="eaz" type="number" min="0" max="359" value="${n.antenna.azimuth || 0}"></label> <label>Tilt ° <input id="etilt" type="range" min="0" max="90" value="${n.antenna.tilt || 0}"> <b id="etv">${n.antenna.tilt || 0}</b></label><br><button id="aimat" class="small">Aim at another node</button></div>` : "") +
    (n.local ? `<br><button id="rm" class="small">Remove this node</button>` : "");
}
function select(n, marker) {
  showTab("zones");
  selectedMarker?.getElement()?.classList.remove("sel");
  selectedMarker = marker; marker.getElement()?.classList.add("sel");
  $("info").innerHTML = nodeDetails(n);
  if (n.signals?.length && !n.signals.some(x => x.mhz === Number($("freq").value))) { $("freq").value = n.signals[0].mhz; $("freq").onchange(); } // show the zone on a band the node really uses
  if ($("rm")) $("rm").onclick = () => { store("skein_nodes_local", localSkein().filter(x => !(x.lat === n.lat && x.lon === n.lon))); skeinNodes = skeinNodes.filter(x => x !== n); drawNodes(); $("info").textContent = "Node removed."; };
  const saveAnt = () => { store("skein_nodes_local", localSkein().map(x => (x.lat === n.lat && x.lon === n.lon ? { ...x, antenna: n.antenna } : x))); nodeIconRefresh(); $("info").innerHTML = nodeDetails(n); wireAim(n, marker); computeZones([n], params()); };
  wireAim(n, marker, saveAnt);
  computeZones([n], params());
}
// Adjust the antenna of one of my nodes: direction, tilt (level → straight up), or aim straight at another node.
let aiming = null;
function wireAim(n, marker, save = marker._save) {
  marker._save = save;
  if (!$("eaz")) return;
  $("eaz").onchange = () => { n.antenna.azimuth = ((Number($("eaz").value) % 360) + 360) % 360; save(); };
  $("etilt").oninput = () => { $("etv").textContent = $("etilt").value; };
  $("etilt").onchange = () => { n.antenna.tilt = Number($("etilt").value); save(); };
  $("aimat").onclick = () => { aiming = { n, save }; status("Click the node to point at."); };
}
const nodeIconRefresh = () => {};
function aimAt(target) {
  const { n, save } = aiming; aiming = null;
  const d = Prop.distKm(n.lat, n.lon, target.lat, target.lon) * 1000;
  if (d < 20) return status("That is the same place.");
  const dh = elevation(target.lat, target.lon) + (target.h || 5) - elevation(n.lat, n.lon) - (n.h || 5);
  n.antenna.azimuth = Math.round(Prop.bearing(n.lat, n.lon, target.lat, target.lon));
  n.antenna.tilt = Math.max(0, Math.min(90, Math.round((Math.atan2(dh, d) * 180) / Math.PI)));
  status(`Aimed at ${n.antenna.azimuth}°, tilt ${n.antenna.tilt}° (${Math.round(d)} m away).`);
  save();
}
function drawNodes() {
  layers.skein.clearLayers(); layers.mesh.clearLayers();
  const add = (n, group, color, r) => {
    const m = L.marker([n.lat, n.lon], { icon: nodeIcon(color, r), riseOnHover: true }).addTo(group);
    m.on("click", ev => { L.DomEvent.stopPropagation(ev); aiming ? aimAt(n) : linking ? pickLink(n) : select(n, m); });
  };
  const onlyRouters = $("routers").checked;
  for (const n of meshNodes) if (!onlyRouters || ROUTER_ROLES.has(n.role)) add(n, layers.mesh, ROUTER_ROLES.has(n.role) ? "#1565c0" : "#5b9bd5", ROUTER_ROLES.has(n.role) ? 22 : 16);
  for (const n of skeinNodes) add(n, layers.skein, "#00a86b", 30);
  $("counts").textContent = `${skeinNodes.length} Skein · ${meshNodes.length.toLocaleString("en")} Meshtastic`;
}
const localSkein = () => store("skein_nodes_local") || [];

// ── Click on the map: read the zone grid, or place a node ────────────────────
map.on("click", ev => {
  if (aiming) return aimAt({ lat: ev.latlng.lat, lon: ev.latlng.lng });
  if (linking) return pickLink({ lat: ev.latlng.lat, lon: ev.latlng.lng, kind: "point", role: "POINT" });
  if (adding) {
    adding = false; $("add").classList.remove("on"); map.getContainer().style.cursor = "";
    const mine = localSkein(), spec = { lat: +ev.latlng.lat.toFixed(5), lon: +ev.latlng.lng.toFixed(5), h: Number($("txh").value), antenna: antennaForm(), signals: signalsForm() };
    if (!spec.signals.length) return status("Tick at least one signal (band) for your node first.");
    const node = { ...spec, local: true, kind: "skein", role: "SKEIN" };
    mine.push(spec); store("skein_nodes_local", mine); skeinNodes.push(node); drawNodes();
    status("Node added (kept in this browser). Use “Export my nodes” to share it.");
    return computeZones([node], params());
  }
  if (!grid) return status("Click a node, or press “Zones for nodes in view”, first.");
  const q = grid.crs.project(ev.latlng), cx = Math.floor((q.x - grid.x0) / grid.cellP), cy = Math.floor((q.y - grid.y0) / grid.cellP);
  const m = cx >= 0 && cx < grid.W && cy >= 0 && cy < grid.H ? grid.base[cy * grid.W + cx] : -Infinity, g = Math.max(0, -m);
  const cm = x => (x < 1 ? `${Math.round(x * 100)} cm` : `${x.toFixed(1)} m`), a = Prop.antennaSize(g, grid.f), rxg = Number($("rxg").value);
  let html;
  if (!(m > -30)) html = "<b>Out of reach</b><br>No antenna up to 30 dBi hears these nodes here (terrain, distance, or behind a directional antenna).";
  else if ($("colorby").value === "quality") {
    const c = Prop.qualityClass(m + rxg);
    html = c < 0 ? `<b>Not heard</b> with a ${rxg} dBi antenna<br>You need ≈ ${g.toFixed(1)} dBi (Yagi ≈ ${a.yagiElements} el., ${cm(a.yagiBoom)})`
      : `<b>${Prop.QUALITY_CLASSES[c].label}</b> · margin ${(m + rxg).toFixed(1)} dB<br>with a ${rxg} dBi receiving antenna`;
  } else {
    const c = Prop.gainClass(g);
    html = `<b>${Prop.GAIN_CLASSES[c].label}</b><br>needs ≈ ${g.toFixed(1)} dBi` + (g > 2.15 ? `<br>Yagi ≈ ${a.yagiElements} elements, boom ${cm(a.yagiBoom)}<br>or dish ≈ ${cm(a.dishDiameter)}` : `<br>A ${cm(a.dipole)} dipole is enough.`);
  }
  L.popup().setLatLng(ev.latlng).setContent(html).openOn(map);
});

// ── Link check: can two nodes talk to each other? ────────────────────────────
function pickLink(n) {
  if (!linkA) {
    linkA = n; linkLayer.clearLayers();
    L.circleMarker([n.lat, n.lon], { radius: 10, color: "#ff2d95", weight: 3, fill: false }).addTo(linkLayer);
    return status("Now click the second node (or any point).");
  }
  const a = linkA; linkA = null;
  setLinking(false);
  checkLink(a, n, params());
}
function setLinking(on) {
  linking = on; linkA = null;
  $("link").classList.toggle("on", on);
  $("link").textContent = on ? "Cancel" : "Pick two points";
  map.getContainer().style.cursor = on ? "crosshair" : "";
  if (on) { showTab("link"); linkLayer.clearLayers(); status("Click the first node (or any point)."); } else status("");
}
// Margin (dB) of a link row with other antenna heights at both ends (same terrain profile, worst direction).
function marginWith(prof, stepM, row, hA, hB, p, a, b) {
  const loss = Math.max(Prop.pathLoss(prof, stepM, row.f, hA, hB), Prop.pathLoss(Array.from(prof).reverse(), stepM, row.f, hB, hA));
  const { eA, eB, gA, gB } = hopGains(a, b, row.f, p);
  return Math.min(eA + gB - loss, eB + gA - loss) - row.sens;
}
// What would make this link work, or go faster: another LoRa preset, higher antennas, a second radio.
function optimise(prof, stepM, p, hA, hB, rows, a, b) {
  const tips = [], best = rows.reduce((x, y) => (y.margin > x.margin ? y : x)), cur = currentPreset();
  if (LORA(best.f)) {
    const m = q => best.margin + (best.sens - q.sens); // the margin with preset q instead
    if (best.margin >= 0) {
      const fast = Prop.LORA_PRESETS.filter(q => m(q) >= 10).pop(); // the fastest one that stays reliable
      if (fast && Prop.loraBitrate(fast) > Prop.loraBitrate(cur) * 1.05)
        tips.push(`Faster: <b>${fast.label}</b> still leaves a ${m(fast).toFixed(0)} dB margin and carries ${(Prop.loraBitrate(fast) / Prop.loraBitrate(cur)).toFixed(1)}× more (${kbps(fast)}).`);
      else if (best.margin < 10) {
        const safe = Prop.LORA_PRESETS.filter(q => m(q) >= 10).pop();
        if (safe && safe !== cur) tips.push(`More reliable: <b>${safe.label}</b> raises the margin to ${m(safe).toFixed(0)} dB (${kbps(safe)}).`);
      }
    } else {
      const works = Prop.LORA_PRESETS.filter(q => m(q) >= 3).pop();
      tips.push(works ? `Longer range: with <b>${works.label}</b> the link works (margin +${m(works).toFixed(0)} dB, ${kbps(works)}).`
        : `Even <b>${Prop.LORA_PRESETS[0].label}</b>, the longest-range preset, leaves it ${(-m(Prop.LORA_PRESETS[0])).toFixed(0)} dB short.`);
    }
  }
  if (best.margin < 3) {
    let h = Math.ceil(Math.max(hA, hB)) + 1, mh = -Infinity;
    for (; h <= 60; h++) if ((mh = marginWith(prof, stepM, best, h, h, p, a, b)) >= 3) break;
    tips.push(h <= 60 ? `Higher: with both antennas <b>${h} m</b> above the ground (now ${hA} and ${hB} m), ${bandName(best.f)} works with a +${mh.toFixed(0)} dB margin.`
      : "Even 60 m masts at both ends do not clear the terrain: put a relay in between.");
  }
  if (LORA(best.f) && best.margin >= 0)
    tips.push(`Speed with ${cur.label}: ${kbps(cur)} on the air, about <b>${Math.round(Prop.loraThroughput(cur))} bit/s</b> of file data sustained with the 10 % duty cycle. A second radio on another frequency at each end (or a 433 MHz one) doubles it: Skein uses both at once.`);
  if (rows.length > 1 && rows.filter(r => r.ok).length > 1) tips.push(`Both nodes share ${rows.filter(r => r.ok).map(r => bandName(r.f)).join(" and ")} and the link works on each: Skein spreads the traffic over all of them.`);
  if (tips.length && LORA(best.f)) tips.push("Every node on a LoRa link must use the same preset and frequency (<code>skein radio</code> shows and sets them).");
  return tips.length ? `<b>Make it work, or go faster</b><ul>${tips.map(t => `<li>${t}</li>`).join("")}</ul>` : "";
}
const fmtM = m => (m < 1 ? `${Math.round(m * 100)} cm` : `${m.toFixed(1)} m`);
async function checkLink(a, b, p) {
  const dKm = Prop.distKm(a.lat, a.lon, b.lat, b.lon);
  if (dKm < 0.05) return status("These two points are the same place.");
  if (dKm > 200) return status("Too far apart (200 km max).");
  showTab("link");
  $("linkopt").innerHTML = "";
  status("Loading terrain…");
  await prefetch((a.lat + b.lat) / 2, (a.lon + b.lon) / 2, dKm / 2 + 2);
  const step = Math.max(STEP, (dKm * 1000) / 600), n = Math.round((dKm * 1000) / step), prof = new Float32Array(n + 1);
  for (let i = 0; i <= n; i++) {
    const t = i / n;
    prof[i] = elevation(a.lat + (b.lat - a.lat) * t, a.lon + (b.lon - a.lon) * t);
  }
  const hA = a.h || p.txH, hB = b.h || p.txH, stepM = (dKm * 1000) / n, rev = Array.from(prof).reverse();
  // Bands to test: those both nodes transmit on, or just the selected one.
  const common = a.signals && b.signals ? a.signals.filter(x => b.signals.some(y => y.mhz === x.mhz)).map(x => x.mhz) : [p.f];
  if (!common.length) { $("linkres").innerHTML = "<b style='color:#d33'>✘ Not connected</b><br>These two nodes share no band (they transmit on different frequencies)."; status(""); return; }
  const rows = [];
  for (const f of common) {
    const loss = Math.max(Prop.pathLoss(prof, stepM, f, hA, hB), Prop.pathLoss(rev, stepM, f, hB, hA)); // worst direction
    const sens = sensFor(f, p), { eA, eB, gA, gB } = hopGains(a, b, f, p);
    const margin = Math.min(eA + gB - loss, eB + gA - loss) - sens, free = Prop.fspl(dKm, f);
    rows.push({ f, loss, free, margin, ok: margin >= 0, gA, gB, sens });
  }
  const okAny = rows.some(r => r.ok), best = rows.reduce((x, y) => (y.margin > x.margin ? y : x));
  const line = r => `<b>${bandName(r.f)}</b>: ${r.ok ? "✔" : "✘"} margin ${r.margin >= 0 ? "+" : ""}${r.margin.toFixed(1)} dB · loss ${r.loss.toFixed(0)} dB (free space ${r.free.toFixed(0)} + terrain ${Math.max(0, r.loss - r.free).toFixed(0)})`;
  const extra = best.loss - best.free, miss = Math.max(0, -best.margin), need = Prop.antennaSize(miss / 2 + Math.max(best.gA, best.gB), best.f);
  $("linkres").innerHTML = `<b style="color:${okAny ? "#1e9e5a" : "#d33"}">${okAny ? "✔ Direct link works" : "✘ No direct link"}</b> · ${dKm.toFixed(1)} km<br>` + rows.map(line).join("<br>") + "<br>" +
    (extra < 3 ? "Clear line of sight." : extra < 12 ? "Partly blocked by the terrain." : "Blocked by the terrain.") +
    (okAny ? "" : `<br>Missing ${miss.toFixed(0)} dB on the best band: add ≈ ${(miss / 2).toFixed(0)} dBi at <i>each</i> end (Yagi ≈ ${need.yagiElements} el., ${fmtM(need.yagiBoom)})` + (miss / 2 > 20 ? ", but that is unrealistic: raise the antennas or add a relay in between." : "."));
  const ok = okAny;
  linkLayer.clearLayers();
  L.polyline([[a.lat, a.lon], [b.lat, b.lon]], { color: ok ? "#1e9e5a" : "#d33", weight: 4, dashArray: ok ? null : "8 8" }).addTo(linkLayer);
  for (const e of [a, b]) L.circleMarker([e.lat, e.lon], { radius: 9, color: "#ff2d95", weight: 3, fill: false }).addTo(linkLayer);
  drawProfile(prof, stepM, p, hA, hB);
  $("linkopt").innerHTML = optimise(prof, stepM, p, hA, hB, rows, a, b);
  $("sharelink").hidden = false;
  $("sharelink").onclick = () => {
    const u = `${location.origin}${location.pathname}?link=${[a.lat, a.lon, b.lat, b.lon].map(x => x.toFixed(5)).join(",")}&relays=${$("relays").value}`;
    navigator.clipboard?.writeText(u).then(() => status("Link copied: whoever opens it sees this check."), () => status(u));
  };
  const j = startJob();
  $("linkres").innerHTML += await meshPath(a, b, p, dKm, okAny, j);
  endJob(j);
  status(j.cancelled ? "Stopped." : "");
}
function drawProfile(prof, stepM, p, hA, hB) {
  const cv = $("profile"); cv.style.display = "block";
  const ctx = cv.getContext("2d"), W = cv.width, H = cv.height, n = prof.length - 1;
  const hs = [prof[0] + hA, prof[n] + hB], lo = Math.min(...prof) - 20, hi = Math.max(...prof, ...hs) + 20;
  const X = i => (i / n) * W, Y = h => H - ((h - lo) / (hi - lo)) * H;
  ctx.clearRect(0, 0, W, H);
  ctx.beginPath(); ctx.moveTo(0, H);
  for (let i = 0; i <= n; i++) ctx.lineTo(X(i), Y(prof[i]));
  ctx.lineTo(W, H); ctx.fillStyle = "#8a7a5c"; ctx.fill();
  ctx.beginPath(); ctx.moveTo(0, Y(hs[0])); ctx.lineTo(W, Y(hs[1]));
  ctx.strokeStyle = "#ff2d95"; ctx.lineWidth = 3; ctx.stroke();
  // Labels with a halo in the panel colour, readable over the terrain too.
  ctx.font = "20px system-ui"; ctx.lineJoin = "round"; ctx.lineWidth = 5;
  ctx.strokeStyle = getComputedStyle(cv).backgroundColor; ctx.fillStyle = getComputedStyle(cv).color;
  const label = (t, x) => { ctx.strokeText(t, x, 26); ctx.fillText(t, x, 26); };
  label(`highest ${Math.round(Math.max(...prof))} m`, 8);
  const km = `${((n * stepM) / 1000).toFixed(1)} km`;
  label(km, W - ctx.measureText(km).width - 8);
}

// ── Node form: antenna type + length, several signals ───────────────────────
const antennaForm = () => ({ type: $("atype").value, size: Number($("asize").value) || 0, azimuth: Number($("aaz").value) || 0, tilt: Number($("atilt").value) || 0 });
const signalsForm = () => BANDS.filter(f => $("s" + f).checked).map(f => ({ mhz: f, dbm: Number($("p" + f).value) }));
function formReadout() {
  const a = antennaForm();
  const dir = Prop.ANTENNAS[a.type].directional;
  $("asize").disabled = a.type === "dipole";
  $("azrow").style.display = $("tiltrow").style.display = dir ? "" : "none";
  $("again").textContent = BANDS.map(f => `${bandName(f)}: ${Prop.antennaGain(a.type, a.size, f).toFixed(1)} dBi`).join(" · ") +
    (dir ? ` · beam ${Math.round(Prop.beamwidth(a.type, Prop.antennaGain(a.type, a.size, 868)))}° wide, pointing ${a.azimuth}° (0 = north, 90 = east), tilted ${a.tilt}° (0 = level, 90 = straight up)` : " · covers all directions");
}
for (const [k, v] of Object.entries(Prop.ANTENNAS)) $("atype").add(new Option(v.label, k));
$("atype").value = "omni"; $("asize").value = "0.5";
$("atype").onchange = () => { $("asize").value = { dipole: 0, omni: 0.5, yagi: 0.6, panel: 0.2, dish: 0.6 }[$("atype").value]; formReadout(); };
for (const id of ["asize", "aaz", "atilt", ...BANDS.map(f => "s" + f)]) $(id).oninput = $(id).onchange = formReadout;
formReadout();

// ── Link through the network: other nodes can relay ──────────────────────────
// Margin (dB) of the single hop a -> b on band f, worst direction, with real terrain (tiles must be prefetched).
function pairMargin(a, b, f, p) {
  const dKm = Prop.distKm(a.lat, a.lon, b.lat, b.lon), n = Math.max(2, Math.round((dKm * 1000) / Math.max(STEP, (dKm * 1000) / 400)));
  const prof = new Float32Array(n + 1), stepM = (dKm * 1000) / n;
  for (let i = 0; i <= n; i++) prof[i] = elevation(a.lat + ((b.lat - a.lat) * i) / n, a.lon + ((b.lon - a.lon) * i) / n);
  const hA = a.h || p.txH, hB = b.h || p.txH, sens = sensFor(f, p);
  const loss = Math.max(Prop.pathLoss(prof, stepM, f, hA, hB), Prop.pathLoss(Array.from(prof).reverse(), stepM, f, hB, hA));
  const { eA, eB, gA, gB } = hopGains(a, b, f, p);
  return Math.min(eA + gB - loss, eB + gA - loss) - sens;
}
// Approximate distance (km) from point n to the segment a-b.
function segDistKm(n, a, b) {
  const k = Math.cos((a.lat * Math.PI) / 180), P = o => [o.lon * k * 111.32, o.lat * 110.57];
  const [px, py] = P(n), [ax, ay] = P(a), [bx, by] = P(b), dx = bx - ax, dy = by - ay;
  const t = Math.max(0, Math.min(1, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy || 1)));
  return Math.hypot(px - (ax + t * dx), py - (ay + t * dy));
}
const nodeName = n => `${n.kind === "skein" ? "Skein node" : n.kind === "mesh" ? "Meshtastic " + (ROUTER_ROLES.has(n.role) ? "router" : "node") : "point"} (${n.lat.toFixed(3)}, ${n.lon.toFixed(3)})`;
async function meshPath(a, b, p, dKm, directOk, j = {}) {
  const mode = $("relays").value, f = p.f, hopMax = 60;
  if (directOk) return "<br><b>No relay needed:</b> the direct link works.";
  const pool = [...skeinNodes, ...(mode === "skein" ? [] : meshNodes.filter(n => mode === "all" || ROUTER_ROLES.has(n.role)))]
    .filter(n => n !== a && n !== b && (n.signals ? n.signals.some(x => x.mhz === f) : true));
  const corridor = Math.max(10, dKm * 0.4);
  const cand = pool.map(n => ({ n, d: segDistKm(n, a, b) })).filter(x => x.d <= corridor).sort((x, y) => x.d - y.d).slice(0, 50).map(x => x.n);
  if (!cand.length) return `<br><b>Through the network:</b> no relay node within ${corridor.toFixed(0)} km of the line between the two points.`;
  status(`Searching a route through ${cand.length} relay nodes…`);
  await prefetch((a.lat + b.lat) / 2, (a.lon + b.lon) / 2, dKm / 2 + corridor + 5);
  const nodes = [a, ...cand, b], N = nodes.length, cache = new Map();
  const ok = async (i, j) => {
    const k = i < j ? i * N + j : j * N + i;
    if (!cache.has(k)) {
      const d = Prop.distKm(nodes[i].lat, nodes[i].lon, nodes[j].lat, nodes[j].lon);
      cache.set(k, d <= hopMax ? pairMargin(nodes[i], nodes[j], f, p) : -Infinity);
      if (cache.size % 15 === 0) await tick();
    }
    return cache.get(k) >= 0;
  };
  const prev = new Array(N).fill(-2), queue = [0];
  prev[0] = -1;
  for (let h = 0; h < queue.length && prev[N - 1] === -2 && !j.cancelled; h++) {
    for (let k = 1; k < N; k++) if (prev[k] === -2 && (await ok(queue[h], k))) { prev[k] = queue[h]; queue.push(k); }
  }
  if (j.cancelled) return "<br>Relay search stopped.";
  linkLayer.eachLayer(l => l.options?.mesh && linkLayer.removeLayer(l));
  if (prev[N - 1] === -2) {
    let near = 0, gap = Infinity;
    for (const i of queue) { const g = Prop.distKm(nodes[i].lat, nodes[i].lon, b.lat, b.lon); if (g < gap) { gap = g; near = i; } }
    return `<br><b style="color:#d33">✘ No route through the network either</b> (${cand.length} relay${cand.length > 1 ? "s" : ""} tried, ${queue.length - 1} reached from the first point).` +
      (near ? `<br>The signal gets as far as ${nodeName(nodes[near])}, ${gap.toFixed(1)} km short of the other point: a relay between them would close the gap.` : "<br>The first point cannot even reach a relay: add a node close to it.");
  }
  const route = [];
  for (let i = N - 1; i >= 0; i = prev[i]) route.unshift(i);
  let worst = Infinity;
  for (let k = 0; k + 1 < route.length; k++) {
    const m = pairMargin(nodes[route[k]], nodes[route[k + 1]], f, p);
    worst = Math.min(worst, m);
    L.polyline([[nodes[route[k]].lat, nodes[route[k]].lon], [nodes[route[k + 1]].lat, nodes[route[k + 1]].lon]], { color: "#1e9e5a", weight: 4, mesh: true }).addTo(linkLayer);
  }
  const kinds = new Set(route.map(i => nodes[i].kind));
  return `<br><b style="color:#1e9e5a">✔ Connected through the network</b>: ${route.length - 1} hops, weakest hop margin +${worst.toFixed(1)} dB<br>` +
    route.slice(1, -1).map(i => "via " + nodeName(nodes[i])).join("<br>") +
    (kinds.has("mesh") ? "<br><small>Goes through Meshtastic nodes: they would need to run Skein too (a plain Meshtastic radio does not repeat Skein packets, Skein does its own routing).</small>" : "");
}

// ── Wiring ───────────────────────────────────────────────────────────────────
// LoRa presets: range against speed.
for (const q of Prop.LORA_PRESETS) $("preset").add(new Option(`${q.label} · ${kbps(q)} · ${q.sens} dBm`, q.key));
$("preset").value = "long-fast";
function presetInfo() {
  const lora = LORA(Number($("freq").value));
  $("presetrow").hidden = !lora;
  if (!lora) return ($("presetinfo").textContent = "");
  const q = currentPreset(), gain = Prop.LORA_PRESETS[2].sens - q.sens;
  $("presetinfo").innerHTML = `${Prop.loraAirtime(q, 255).toFixed(1)} s on the air per full packet, about ${Math.round(Prop.loraThroughput(q))} bit/s of data sustained (10 % duty cycle). ` +
    (Math.abs(gain) < 0.1 ? "The Meshtastic default." : `${gain > 0 ? "+" : ""}${gain.toFixed(1)} dB against LongFast: ${gain > 0 ? "×" + (10 ** (gain / 20)).toFixed(2) + " the range" : "÷" + (10 ** (-gain / 20)).toFixed(2) + " the range"} in open terrain, ${(Prop.loraBitrate(q) / Prop.loraBitrate(Prop.LORA_PRESETS[2])).toFixed(2)}× the speed.`) +
    " Every node of a link must use the same preset.";
}
$("preset").onchange = () => { $("sens").value = currentPreset().sens; presetInfo(); if (grid) status("Preset changed: press “Zones for nodes in view” again to update the zones."); };
$("freq").onchange = () => {
  const f = Number($("freq").value), d = PRESETS[f];
  $("eirp").value = d.eirp; $("sens").value = LORA(f) ? currentPreset().sens : d.sens;
  presetInfo(); legend(f);
};
$("zones").onclick = () => computeZones(visibleNodes(), params());
$("clear").onclick = () => { if (zoneLayer) map.removeLayer(zoneLayer); zoneLayer = grid = null; $("zonestats").textContent = ""; $("zonesize").textContent = ""; status(""); };
$("link").onclick = () => setLinking(!linking);
$("colorby").onchange = paintZones;
$("rxg").onchange = () => { $("rxpick").value = "custom"; showShop(); paintZones(); };

// ── Receiving antenna choices: each size is 1 m longer than the last ─────────
// Sizes grow by 1 m on the sub-GHz bands. Above 1 GHz the wavelength is short, so the same gain needs far smaller antennas.
const rxSizes = (type, f) => {
  const big = { omni: [1, 2, 3, 4], yagi: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10], panel: [1, 2, 3], dish: [1, 2, 3, 4, 5, 6] }[type];
  return f >= 1000 ? { omni: [0.25, 0.5, 1], yagi: [0.25, 0.5, 1, 1.5, 2], panel: [0.1, 0.2, 0.3, 0.5], dish: [0.3, 0.6, 0.9, 1.2, 1.8] }[type] : big;
};
const RX_CHOICES = f => ["omni", "yagi", "panel", "dish"].map(t => [t, rxSizes(t, f)]);
const RX_QUERY = { omni: "fiberglass omni antenna", yagi: "yagi antenna", panel: "panel antenna", dish: "grid parabolic antenna" };
function fillRxChoices() {
  const f = Number($("freq").value), cur = $("rxpick").value || "custom";
  const o = $("rxpick"); o.innerHTML = "";
  o.add(new Option("Type my own gain below", "custom"));
  o.add(new Option("Stock whip antenna (2 dBi)", "stock"));
  for (const [type, sizes] of RX_CHOICES(f)) {
    const g = document.createElement("optgroup"); g.label = Prop.ANTENNAS[type].label;
    for (const s of sizes) g.appendChild(new Option(`${s} m · ${Prop.antennaGain(type, s, f).toFixed(1)} dBi · hears ×${(10 ** ((Prop.antennaGain(type, s, f) - 2.15) / 20)).toFixed(1)} farther${Prop.ANTENNAS[type].directional ? " (aimed)" : ""}`, `${type}:${s}`));
    o.appendChild(g);
  }
  o.value = [...o.options].some(x => x.value === cur) ? cur : "custom";
}
function showShop() {
  const v = $("rxpick").value, f = Number($("freq").value);
  if (v === "custom" || v === "stock") { $("rxshop").innerHTML = ""; return; }
  const type = v.split(":")[0], q = encodeURIComponent(`${f === 5500 ? "5GHz" : f === 2400 ? "2.4GHz" : f + "MHz"} ${RX_QUERY[type]}`);
  $("rxshop").innerHTML = `Find one: <a href="https://www.amazon.fr/s?k=${q}" target="_blank" rel="noopener">Amazon</a> · <a href="https://www.aliexpress.com/wholesale?SearchText=${q}" target="_blank" rel="noopener">AliExpress</a>` +
    (Prop.ANTENNAS[type].directional ? "<br>Directional: assumed pointed at the node you listen to." : "") + "<br>Check the real length and gain in the listing: cheap sellers often overstate them.";
}
$("rxpick").onchange = () => {
  const v = $("rxpick").value;
  if (v === "stock") $("rxg").value = 2;
  else if (v !== "custom") { const [t, s] = v.split(":"); $("rxg").value = Prop.antennaGain(t, Number(s), Number($("freq").value)).toFixed(1); }
  showShop(); paintZones();
};
const refreshRx = () => { fillRxChoices(); const v = $("rxpick").value; if (v !== "custom" && v !== "stock") { const [t, s] = v.split(":"); $("rxg").value = Prop.antennaGain(t, Number(s), Number($("freq").value)).toFixed(1); } showShop(); };
{ const prev = $("freq").onchange; $("freq").onchange = () => { prev(); refreshRx(); if (grid) paintZones(); }; }

// ── Settings kept in this browser ────────────────────────────────────────────
const KEEP = ["freq", "preset", "eirp", "sens", "ngain", "txh", "rxh", "maxkm", "colorby", "zonesrc", "relays", "rxg", "routers"];
{
  const o = store("skein_settings") || {};
  for (const id of KEEP) if (id in o) $(id).type === "checkbox" ? ($(id).checked = !!o[id]) : ($(id).value = o[id]);
  refreshRx();
  if (o.rxpick && [...$("rxpick").options].some(x => x.value === o.rxpick)) { $("rxpick").value = o.rxpick; showShop(); }
  presetInfo();
  showTab(store("skein_tab") || "zones");
}
document.querySelector("aside").addEventListener("change", () => {
  const o = { rxpick: $("rxpick").value };
  for (const id of KEEP) o[id] = $(id).type === "checkbox" ? $(id).checked : $(id).value;
  store("skein_settings", o);
});

// ── Go to a place ────────────────────────────────────────────────────────────
function goPlace(p) {
  $("places").hidden = true;
  const bb = p.boundingbox?.map(Number);
  bb ? map.fitBounds([[bb[0], bb[2]], [bb[1], bb[3]]], { maxZoom: 13 }) : map.setView([+p.lat, +p.lon], 12);
}
$("search").onsubmit = async e => {
  e.preventDefault();
  const text = $("q").value.trim(), ll = text.match(/^(-?\d+(?:\.\d+)?)\s*[,; ]\s*(-?\d+(?:\.\d+)?)$/);
  if (!text) return;
  if (ll) return map.setView([+ll[1], +ll[2]], 12); // "48.85, 2.35"
  status("Searching…");
  try {
    const url = `https://nominatim.openstreetmap.org/search?format=jsonv2&limit=6&viewbox=-5.5,51.3,9.8,41.2&q=${encodeURIComponent(text)}`;
    const list = await (await fetch(url, { headers: { "Accept-Language": "fr,en" } })).json();
    if (!list.length) return status(`Nothing found for “${text}”.`);
    status("");
    if (list.length === 1) return goPlace(list[0]);
    $("places").replaceChildren(...list.map(p => { const b = document.createElement("button"); b.type = "button"; b.textContent = p.display_name; b.onclick = () => goPlace(p); return b; }));
    $("places").hidden = false;
  } catch (err) {
    status("Place search needs internet, and it is not answering right now.");
  }
};
let meMarker = null;
$("locate").onclick = () => {
  if (!navigator.geolocation) return status("This browser cannot give your position.");
  status("Finding your position…");
  navigator.geolocation.getCurrentPosition(pos => {
    const ll = [pos.coords.latitude, pos.coords.longitude];
    meMarker?.remove();
    meMarker = L.circleMarker(ll, { radius: 8, color: "#fff", weight: 3, fillColor: "#ff2d95", fillOpacity: 1 }).addTo(map).bindTooltip("You are here");
    map.setView(ll, Math.max(map.getZoom(), 12));
    status("You are the pink dot. Click a node near you, or use “Link” to check a link from here.");
  }, () => status("Position not available (permission refused, or no signal)."), { timeout: 10000 });
};
// Escape leaves whatever mode is on.
document.addEventListener("keydown", e => {
  if (e.key !== "Escape") return;
  if (linking) setLinking(false);
  if (adding) { adding = false; $("add").classList.remove("on"); map.getContainer().style.cursor = ""; }
  aiming = null;
  if (job) job.cancelled = true;
  $("places").hidden = true;
  status("");
});
$("add").onclick = () => { adding = !adding; $("add").classList.toggle("on", adding); map.getContainer().style.cursor = adding ? "crosshair" : ""; status(adding ? "Click the map where your Skein node is." : ""); };
$("export").onclick = () => { const t = JSON.stringify(localSkein(), null, 1); navigator.clipboard?.writeText(t); $("exported").value = t; status("Copied. Send it as a pull request to site/data/skein-nodes.json."); };
$("routers").onchange = drawNodes;
for (const [id, key] of [["l-skein", "skein"], ["l-mesh", "mesh"], ["l-masts", "masts"]]) {
  $(id).onchange = async () => {
    if (!$(id).checked) return map.removeLayer(layers[key]);
    if (key === "masts" && !masts) {
      masts = await fetch("data/emitters.json").then(r => r.json());
      masts.forEach(e => L.circleMarker([e[0], e[1]], { radius: 2.5, color: "#777", weight: 0, fillOpacity: 0.6, interactive: false }).addTo(layers.masts));
    }
    layers[key].addTo(map);
  };
}
legend(Number($("freq").value));

Promise.all([fetch("data/meshtastic.json").then(r => r.json()), fetch("data/skein-nodes.json").then(r => r.json()).catch(() => [])]).then(([mesh, skein]) => {
  meshNodes = mesh.map(([lat, lon, role, hw]) => ({ lat, lon, role, hw, kind: "mesh" }));
  skeinNodes = [...skein.map(n => ({ ...n, kind: "skein", role: n.role || "SKEIN" })), ...localSkein().map(n => ({ ...n, local: true, kind: "skein", role: n.role || "SKEIN" }))];
  drawNodes();
});

// Shareable view: ?view=lat,lon,zoom&zones=1 opens there (and computes the zones of the nodes in view).
const q = new URLSearchParams(location.search);
if (q.get("relays")) $("relays").value = q.get("relays");
if (q.get("link")) {
  const [a, b, c, d] = q.get("link").split(",").map(Number);
  map.fitBounds([[a, b], [c, d]]);
  setTimeout(() => checkLink({ lat: a, lon: b, kind: "point" }, { lat: c, lon: d, kind: "point" }, params()), 800);
}
if (q.get("view")) {
  const [la, lo, z] = q.get("view").split(",").map(Number);
  map.setView([la, lo], z || 9);
  if (q.get("zones")) map.once("moveend", () => setTimeout(() => $("zones").click(), 800));
}
