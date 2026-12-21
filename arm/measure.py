#!/usr/bin/env python3
"""Headless acceptance measure for the arm64 kernel build (CI only).

Runs the built Chromium headless with fingerprint switches and checks:
checkerboard canvas readback byte-exact (r3), deviceMemory==8,
Intl locale follows --lang, WebGL non-RGBA readPixels does not crash,
text-canvas hash stable for same seed / different for another seed.
Writes measure.json; exit 0 only if all checks pass.
"""
import json
import os
import subprocess
import sys
import tempfile
import urllib.parse

HTML = """<!doctype html><meta charset=utf-8><body><script>
function hash(s){let h=5381;for(let i=0;i<s.length;i++){h=((h<<5)+h+s.charCodeAt(i))>>>0}return h.toString(16)}
const out={};
// checkerboard 16x16 exactness
try{
  const c=document.createElement('canvas');c.width=16;c.height=16;
  const x=c.getContext('2d');
  for(let j=0;j<16;j++)for(let i=0;i<16;i++){x.fillStyle=((i+j)%2)?'#000':'#fff';x.fillRect(i,j,1,1)}
  const d=x.getImageData(0,0,16,16).data;let exact=true;
  for(let j=0;j<16&&exact;j++)for(let i=0;i<16;i++){
    const v=((i+j)%2)?0:255,o=(j*16+i)*4;
    if(d[o]!==v||d[o+1]!==v||d[o+2]!==v||d[o+3]!==255){exact=false;break}
  }
  out.checker_exact=exact;
}catch(e){out.checker_exact=false;out.checker_err=String(e)}
// text canvas hash
try{
  const c=document.createElement('canvas');c.width=280;c.height=60;
  const x=c.getContext('2d');x.font='16px Arial';
  x.fillText('CilantroTab measure 12345',4,24);
  x.fillStyle='rgba(10,120,200,0.7)';x.fillText('second line!',4,46);
  out.text_hash=hash(c.toDataURL());
}catch(e){out.text_hash='err:'+e}
out.device_memory=navigator.deviceMemory;
out.intl_locale=Intl.DateTimeFormat().resolvedOptions().locale;
out.language=navigator.language;
out.hardware_concurrency=navigator.hardwareConcurrency;
out.ua=navigator.userAgent;
// WebGL non-RGBA readPixels must not crash the renderer
try{
  const gl=document.createElement('canvas').getContext('webgl');
  if(gl){
    const px=new Uint8Array(4*4);
    gl.readPixels(0,0,4,4,gl.ALPHA,gl.UNSIGNED_BYTE,px);
    const px2=new Uint8Array(4*4*4);
    gl.readPixels(0,0,4,4,gl.RGBA,gl.UNSIGNED_BYTE,px2);
    out.webgl_readpixels='ok';
    const ext=gl.getExtension('WEBGL_debug_renderer_info');
    out.webgl_renderer=ext?gl.getParameter(ext.UNMASKED_RENDERER_WEBGL):gl.getParameter(gl.RENDERER);
  }else out.webgl_readpixels='no-context';
}catch(e){out.webgl_readpixels='err:'+e}
document.body.textContent='MEASURE:'+JSON.stringify(out);
</script></body>"""


def run_once(binary, seed, lang="de-DE"):
    url = "data:text/html;charset=utf-8," + urllib.parse.quote(HTML)
    with tempfile.TemporaryDirectory() as profile:
        cmd = [
            binary, "--headless=new", "--disable-gpu",
            "--enable-unsafe-swiftshader", "--no-first-run",
            "--no-default-browser-check", "--disable-crashpad",
            f"--user-data-dir={profile}",
            f"--fingerprint={seed}", "--fingerprint-platform=macos",
            f"--lang={lang}", "--virtual-time-budget=8000",
            "--dump-dom", url,
        ]
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
    for line in p.stdout.splitlines():
        if "MEASURE:" in line:
            payload = line.split("MEASURE:", 1)[1]
            # dump-dom may append closing tags after our text
            payload = payload.split("</")[0]
            return json.loads(payload)
    raise RuntimeError(
        f"no MEASURE in output rc={p.returncode} stdout={p.stdout[:500]} "
        f"stderr={p.stderr[:500]}")


def main():
    binary = sys.argv[1]
    seed = 16001331
    a = run_once(binary, seed)
    b = run_once(binary, seed)
    c = run_once(binary, seed + 777)
    checks = {
        "checker_exact": a.get("checker_exact") is True,
        "device_memory_8": a.get("device_memory") == 8,
        "intl_follows_lang": str(a.get("intl_locale", "")).startswith("de"),
        "webgl_no_crash": a.get("webgl_readpixels") == "ok",
        "text_hash_stable": a.get("text_hash") == b.get("text_hash")
        and not str(a.get("text_hash", "")).startswith("err"),
        "text_hash_diff_seed": a.get("text_hash") != c.get("text_hash"),
    }
    result = {"checks": checks, "seed_run": a, "other_seed_text_hash":
              c.get("text_hash"), "all_pass": all(checks.values())}
    with open("measure.json", "w") as f:
        json.dump(result, f, indent=2)
    print(json.dumps(result, indent=2))
    sys.exit(0 if result["all_pass"] else 1)


if __name__ == "__main__":
    main()
