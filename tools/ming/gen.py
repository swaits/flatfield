# /// script
# dependencies = ["gradio_client>=1.5", "httpx"]
# ///
"""Usage: gen.py <prompt_file> <out.png> [size] [seed]"""
import sys, pathlib, httpx, json
from gradio_client import Client
import os
tok = pathlib.Path(os.environ["HF_TOKEN_FILE"]).read_text().strip()
prompt = pathlib.Path(sys.argv[1]).read_text()
size = sys.argv[3] if len(sys.argv) > 3 else "2560 × 1440 · widescreen"
seed = int(sys.argv[4]) if len(sys.argv) > 4 else 42
space = "inclusionAI/ming-image-0-2-design"
c = Client(space, token=tok, verbose=False)
r = c.predict(prompt=prompt, size=size, steps=12, guidance=1.0, seed=seed, randomize=False, api_name="/generate")
url = r["image_data"]
base = "https://inclusionai-ming-image-0-2-design.hf.space"
img = httpx.get(base + url, headers={"Authorization": f"Bearer {tok}"}, timeout=120, follow_redirects=True)
img.raise_for_status()
pathlib.Path(sys.argv[2]).write_bytes(img.content)
print(json.dumps({k: v for k, v in r.items() if k != "prompt"}))
