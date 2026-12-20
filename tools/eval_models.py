#!/usr/bin/env python3
"""
Compare OCR models and render sizes on handwritten pages against hand-corrected ground truth.

Layout (eval/ is git-ignored):
  eval/pages/*.pdf                     test PDFs (name cursive ones with "cursive" in the filename)
  eval/truth/<stem>_pNNN.txt           ground truth per page
  eval/results/<model>/<size>/...      model output per page
  eval/results/report.md               summary table

Usage:
  python tools/eval_models.py --bootstrap          # draft ground truth from the baseline model
  python tools/eval_models.py [--models a,b] [--sizes 3072,2048,1536,1024]
  python tools/eval_models.py --server http://127.0.0.1:8080 --models glm-ocr --sizes 1536
      # same, via an OpenAI-compatible server (llama-server) instead of Ollama
"""

import argparse
import base64
import json
import time
import urllib.request
from pathlib import Path

import pymupdf

ROOT = Path(__file__).resolve().parent.parent
EVAL = ROOT / "eval"
# The app's prompt, so the evaluation measures what the app sends.
OCR_PROMPT = (ROOT / "app/src-tauri/src/prompt.txt").read_text(encoding="utf-8")
OLLAMA = "http://127.0.0.1:11434"
BASELINE = "qwen3-vl:8b-instruct"
DEFAULT_MODELS = [BASELINE, "qwen3.5:9b", "qwen3.5:9b-mlx", "qwen3.5:4b", "glm-ocr"]
DEFAULT_SIZES = ["3072", "2048", "1536", "1024"]


def pages():
    """Yield (page_id, kind, pymupdf page) for every page of every test PDF."""
    for pdf in sorted((EVAL / "pages").glob("*.pdf")):
        kind = "cursive" if "cursive" in pdf.stem.lower() else "print"
        for i, page in enumerate(pymupdf.open(pdf), 1):
            yield f"{pdf.stem}_p{i:03d}", kind, page


def render(page, size):
    """PNG bytes with the page's long edge scaled to `size` pixels.

    A fixed pixel size (not DPI) keeps vector exports, whose pages are huge, from producing
    100M+ pixel images. ~3072 px matches a normal tablet export at 400 DPI."""
    zoom = int(size) / max(page.rect.width, page.rect.height)
    return page.get_pixmap(matrix=pymupdf.Matrix(zoom, zoom)).tobytes("png")


def post(url, body):
    request = urllib.request.Request(url, json.dumps(body).encode(), {"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=600) as response:
        return json.load(response)


def server_ocr(server):
    """An ocr(model, png) function that uses an OpenAI-compatible server (e.g. llama-server)."""
    def ocr(model, png):
        image_url = "data:image/png;base64," + base64.b64encode(png).decode()
        body = {"model": model, "temperature": 0, "messages": [{"role": "user", "content": [
            {"type": "text", "text": OCR_PROMPT},
            {"type": "image_url", "image_url": {"url": image_url}},
        ]}]}
        return post(f"{server}/v1/chat/completions", body)["choices"][0]["message"]["content"]
    return ocr


def ollama_ocr(model, png):
    """OCR one page with the local Ollama, set up as the app sets it up."""
    body = {"model": model, "stream": False, "think": False, "options": {"temperature": 0, "num_ctx": 8192},
            "messages": [{"role": "user", "content": OCR_PROMPT, "images": [base64.b64encode(png).decode()]}]}
    return post(f"{OLLAMA}/api/chat", body)["message"]["content"]


def edit_distance(a, b):
    """Levenshtein distance between two sequences."""
    prev = list(range(len(b) + 1))
    for i, x in enumerate(a, 1):
        cur = [i]
        for j, y in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (x != y)))
        prev = cur
    return prev[-1]


def error_rate(truth, hyp):
    return edit_distance(truth, hyp) / max(len(truth), 1)


def normalise(text):
    """Collapse whitespace so line-wrapping differences don't count as errors."""
    return " ".join(text.split())


def bootstrap(ocr):
    truth_dir = EVAL / "truth"
    truth_dir.mkdir(parents=True, exist_ok=True)
    for page_id, _, page in pages():
        out = truth_dir / f"{page_id}.txt"
        if out.exists():
            print(f"skip {out.name} (exists)")
            continue
        out.write_text(ocr(BASELINE, render(page, "3072")))
        print(f"wrote {out.name} — correct it by hand")


def evaluate(ocr, backend, models, sizes, report):
    test_pages = list(pages())
    truth = {pid: normalise((EVAL / "truth" / f"{pid}.txt").read_text()) for pid, _, _ in test_pages}
    rows = []
    for model in models:
        print(f"== {model}")
        ocr(model, render(test_pages[0][2], "1024"))  # warm-up: exclude model load time
        for size in sizes:
            stats = {"print": [], "cursive": []}
            seconds = []
            out_dir = EVAL / "results" / backend / model.replace(":", "_") / size
            out_dir.mkdir(parents=True, exist_ok=True)
            for pid, kind, page in test_pages:
                png = render(page, size)
                start = time.perf_counter()
                text = ocr(model, png)
                seconds.append(time.perf_counter() - start)
                (out_dir / f"{pid}.md").write_text(text)
                hyp = normalise(text)
                stats[kind].append({"cer": error_rate(truth[pid], hyp),
                                    "wer": error_rate(truth[pid].split(), hyp.split())})
                print(f"  {size:>6} {pid}: {seconds[-1]:.1f}s")
            rows.append((model, size, stats, sum(seconds) / len(seconds)))
    write_report(rows, EVAL / "results" / report)


def write_report(rows, path):
    def avg(scores, metric):
        return f"{100 * sum(s[metric] for s in scores) / len(scores):.1f}%" if scores else "–"

    lines = ["| Model | Size | CER print | WER print | CER cursive | WER cursive | s/page |",
             "|---|---|---|---|---|---|---|"]
    for model, size, stats, secs in rows:
        cells = " | ".join(avg(stats[kind], m) for kind in ("print", "cursive") for m in ("cer", "wer"))
        lines.append(f"| {model} | {size} | {cells} | {secs:.1f} |")
    text = "\n".join(lines) + "\n"
    path.write_text(text)
    print("\n" + text)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bootstrap", action="store_true", help="draft ground truth from the baseline model")
    parser.add_argument("--models", default=",".join(DEFAULT_MODELS))
    parser.add_argument("--sizes", default=",".join(DEFAULT_SIZES))
    parser.add_argument("--server", help="OpenAI-compatible server URL (e.g. llama-server) instead of Ollama")
    parser.add_argument("--report", default="report.md", help="report filename in eval/results/")
    args = parser.parse_args()
    ocr = server_ocr(args.server) if args.server else ollama_ocr
    if args.bootstrap:
        bootstrap(ocr)
    else:
        backend = "server" if args.server else "ollama"
        evaluate(ocr, backend, args.models.split(","), args.sizes.split(","), args.report)


if __name__ == "__main__":
    main()
