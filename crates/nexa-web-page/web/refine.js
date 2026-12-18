// Epoch-synchronized lossless 4:4:4 static-screen tile overlay over the "refine"
// DataChannel (crates/nexa-web/src/refine.rs).
//
// While the desktop is moving, the host sends only tiny epoch invalidations so the live
// WebRTC video shows through with zero latency. Once the screen settles for ~150 ms,
// lossless RGB24 PNG tiles arrive for dirty regions and are composited pixel-aligned
// over <video id="screen">. Idle video repeats keep the same epoch and never clear it.

const HEADER_LEN = 24;

export class RefineOverlay {
  constructor(video, canvas) {
    this.video = video;
    this.canvas = canvas;
    this.ctx = canvas.getContext("2d", { alpha: true });
    this.reset();
  }

  reset() {
    this.epoch = 0n;
    this.frameW = 0;
    this.frameH = 0;
    this.hasTiles = false;
    if (this.canvas.width && this.canvas.height) {
      this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height);
    }
    this.canvas.hidden = true;
  }

  /** Text JSON control message: {t:"e", e:epoch, w, h, clear?:"all", r?:[[x,y,w,h],...]} */
  control(m) {
    if (!m || m.t !== "e") return;
    let nextEpoch;
    try {
      nextEpoch = BigInt(m.e);
    } catch {
      return;
    }
    const w = Number.isInteger(m.w) && m.w > 0 ? m.w : this.frameW;
    const h = Number.isInteger(m.h) && m.h > 0 ? m.h : this.frameH;
    const sizeChanged = w !== this.frameW || h !== this.frameH;

    if (sizeChanged && w > 0 && h > 0) {
      this.frameW = w;
      this.frameH = h;
      this.canvas.width = w;
      this.canvas.height = h;
      this.hasTiles = false;
      this.canvas.hidden = true;
    }

    if (nextEpoch === this.epoch && m.clear !== "all" && !sizeChanged) {
      return;
    }
    this.epoch = nextEpoch;

    if (m.clear === "all" || sizeChanged || !Array.isArray(m.r)) {
      if (this.canvas.width && this.canvas.height) {
        this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height);
      }
      this.hasTiles = false;
      this.canvas.hidden = true;
    } else if (this.hasTiles) {
      // Clear only the changed rectangles so unaffected text stays lossless 4:4:4.
      for (const rect of m.r) {
        if (!Array.isArray(rect) || rect.length < 4) continue;
        this.ctx.clearRect(rect[0], rect[1], rect[2], rect[3]);
      }
    }
  }

  /** Binary NXRF tile: 24-byte header + lossless RGB24 PNG payload. */
  async tile(data) {
    const buf = data instanceof ArrayBuffer ? data : await data.arrayBuffer();
    if (buf.byteLength <= HEADER_LEN) return;
    const view = new DataView(buf);
    // "NXRF"
    if (
      view.getUint8(0) !== 0x4e ||
      view.getUint8(1) !== 0x58 ||
      view.getUint8(2) !== 0x52 ||
      view.getUint8(3) !== 0x46
    ) {
      return;
    }
    const epoch = view.getBigUint64(4, false);
    if (epoch !== this.epoch) return;
    const x = view.getUint16(12, false);
    const y = view.getUint16(14, false);
    const w = view.getUint16(16, false);
    const h = view.getUint16(18, false);
    const fw = view.getUint16(20, false);
    const fh = view.getUint16(22, false);
    if (!w || !h || !fw || !fh) return;

    const blob = new Blob([buf.slice(HEADER_LEN)], { type: "image/png" });
    let bitmap;
    try {
      bitmap = await createImageBitmap(blob);
    } catch {
      return;
    }
    try {
      // Re-check epoch after async decode: drop stale tiles if the screen moved.
      if (epoch !== this.epoch) return;
      if (this.canvas.width !== fw || this.canvas.height !== fh) {
        this.frameW = fw;
        this.frameH = fh;
        this.canvas.width = fw;
        this.canvas.height = fh;
      }
      this.ctx.drawImage(bitmap, x, y, w, h);
      this.hasTiles = true;
      this.layout();
      this.canvas.hidden = false;
    } finally {
      bitmap.close?.();
    }
  }

  /** Aligns the canvas exactly over the rendered <video id="screen"> picture box. */
  layout() {
    if (!this.hasTiles) return;
    const v = this.video;
    const vw = v.videoWidth || this.frameW;
    const vh = v.videoHeight || this.frameH;
    if (!vw || !vh) return;
    const r = v.getBoundingClientRect();
    if (!r.width || !r.height) return;
    const scale = Math.min(r.width / vw, r.height / vh);
    const w = vw * scale;
    const h = vh * scale;
    const stage = this.canvas.offsetParent?.getBoundingClientRect() ?? { left: 0, top: 0 };
    const left = r.left - stage.left + (r.width - w) / 2;
    const top = r.top - stage.top + (r.height - h) / 2;
    this.canvas.style.width = `${w}px`;
    this.canvas.style.height = `${h}px`;
    this.canvas.style.transform = `translate(${left}px, ${top}px)`;
  }
}
