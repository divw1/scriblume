# Plan: Sub-project 1 — Model evaluation

Spec: `docs/specs/2026-12-20-desktop-app-design.md` (section "Dependencies on sub-project 1").

## Outputs

1. Standard and Light tier picks (model, GGUF + mmproj files, minimum RAM).
2. Page render size.
3. Confirmation that a pinned llama.cpp release runs both picks with image input.
4. Whether/how thinking must be disabled for qwen3.5.

## Test machine

MacBook, Apple Silicon, 16 GB RAM, Ollama 0.40.22. (16 GB is also the expected minimum for the
Standard tier, so this is a realistic target machine.)

## Steps

### 1. Test set (needs the user)
- 4–6 pages total, roughly half **print** and half **cursive**, exported as normal (non-vector) PDFs into `eval/pages/`.
- Ground truth: one `eval/truth/<pdf-stem>_pNNN.txt` per page. To save typing, bootstrap it from
  the current `qwen3-vl:8b-instruct` output (step 3 writes it); the user corrects it by hand.
- `eval/` is git-ignored (personal notes). Only the script and the summary results are committed.

### 2. Candidates
Pull with Ollama:
- `qwen3-vl:8b-instruct` (baseline, already installed)
- `qwen3.5:9b`
- `qwen3.5:9b-mlx`
- `qwen3.5:4b` (possible middle ground / Light tier)
- `glm-ocr` (Light tier candidate)

`qwen3.5:27b` is skipped: it needs 17–20 GB, which doesn't fit in 16 GB.

### 3. Evaluation script — `tools/eval_models.py`
- Renders pages with **PyMuPDF** (also proving the poppler-free path).
- For each model × render size (long edge 1024, 1536, 2048 px, plus 400 DPI as the baseline):
  sends the page via Ollama with the existing OCR prompt, `think=False`, and `num_ctx` 8192.
- Applies the existing `merge_lines_into_sentences` so results reflect real output.
- Measures time per page (after one warm-up call per model, so model load time is excluded).
- Scores against ground truth: character error rate (CER) and word error rate (WER), split into
  print and cursive. Edit distance is implemented inline, with no extra dependency.
- Writes `eval/results/<model>/<size>/<page>.md` and `eval/results/report.md`: a table of
  model × size → CER/WER (print, cursive), s/page, and peak memory (from `ollama ps`).
- `--bootstrap` mode: run the baseline only and write its outputs as draft ground truth.

### 4. llama.cpp check
- Download one pinned llama.cpp macOS arm64 release into `eval/llama/`.
- For the top Standard and Light candidates: fetch the GGUF + mmproj from Hugging Face, start
  `llama-server`, and send one print and one cursive page via `/v1/chat/completions` (image as a
  base64 data URL, same prompt).
- Pass if the output is equivalent to the Ollama output (CER within ~1 percentage point) and the
  speed is comparable. Record the exact release, file names, SHA-256 and the server flags needed
  (including any setting to turn off thinking).
- If a pick fails, fall back to the next-best candidate and repeat.

### 5. Decide and record
- Standard = best cursive CER that runs at under ~20 s/page on 16 GB.
- Light = best accuracy among models under ~3 GB.
- Render size = smallest size whose CER is within noise of the best.
- Write `docs/specs/2026-12-20-model-evaluation-results.md` (summary table plus decisions)
  and fill in the "Dependencies" section of the app spec.
- Update the Python tool's default model if a clear winner emerges (a small win today, ahead of the app).

### 6. Before pushing
Run the `code-review` skill and a simplicity check on `tools/eval_models.py`, then open a PR.
