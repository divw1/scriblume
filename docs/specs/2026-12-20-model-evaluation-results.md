# Model evaluation — results

Date: 2026-12-20
Plan: `docs/plans/2026-12-20-model-evaluation.md`
Script: `tools/eval_models.py`

## Setup

- MacBook, Apple Silicon, 16 GB RAM. Ollama 0.40.22; llama.cpp build `b13544`.
- Test set: 3 pages of **print** handwriting (one normal tablet note), with hand-corrected
  ground truth. **No cursive pages were available.**
- Scores: character error rate (CER) and word error rate (WER) after whitespace normalisation,
  using the app's OCR prompt and line merging. Time per page excludes model load time.
- Caveat: the ground truth was drafted from `qwen3-vl:8b-instruct` output and then corrected,
  which may slightly favour that model's formatting.

## Ollama results (print)

| Model | Long edge | CER | WER | s/page |
|---|---|---|---|---|
| qwen3-vl:8b-instruct | 3072 | 0.9% | 3.6% | 31.7 |
| qwen3-vl:8b-instruct | 2048 | 1.0% | 4.4% | 31.8 |
| qwen3-vl:8b-instruct | 1536 | 1.4% | 6.0% | 27.9 |
| qwen3-vl:8b-instruct | 1024 | 2.0% | 6.4% | 17.3 |
| qwen3.5:9b | 3072 | 2.2% | 7.2% | 82.6 |
| qwen3.5:9b | 2048 | 1.9% | 6.4% | 32.8 |
| qwen3.5:9b | 1536 | 2.5% | 9.0% | 20.1 |
| qwen3.5:9b | 1024 | 2.6% | 10.6% | 10.0 |
| qwen3.5:9b-mlx | 3072 | 3.1% | 10.3% | 84.3 |
| qwen3.5:9b-mlx | 2048 | 1.5% | 6.9% | 36.3 |
| qwen3.5:9b-mlx | 1536 | 1.4% | 6.5% | 23.8 |
| qwen3.5:9b-mlx | 1024 | 2.0% | 7.6% | 17.6 |
| qwen3.5:4b | 3072 | 3.5% | 16.3% | 56.4 |
| qwen3.5:4b | 2048 | 2.5% | 10.2% | 21.8 |
| qwen3.5:4b | 1536 | 3.7% | 13.8% | 14.1 |
| qwen3.5:4b | 1024 | 2.6% | 10.7% | 10.0 |
| glm-ocr | 3072 | 4.8% | 7.6% | 9.7 |
| glm-ocr | 2048 | 4.8% | 7.6% | 9.8 |
| glm-ocr | 1536 | 4.8% | 7.6% | 9.8 |
| glm-ocr | 1024 | 6.8% | 10.6% | 4.2 |

## llama.cpp check (`llama-server` b13544, `/v1/chat/completions`)

| Model (GGUF) | Long edge | CER | WER | s/page | vs Ollama |
|---|---|---|---|---|---|
| Qwen3-VL-8B-Instruct Q4_K_M | 2048 | 0.9% | 3.7% | 31.2 | same |
| Qwen3-VL-8B-Instruct Q4_K_M | 1536 | 1.4% | 5.9% | 27.7 | same |
| GLM-OCR Q8_0 | 2048 | 4.9% | 7.5% | 9.1 | same |
| GLM-OCR Q8_0 | 1536 | 5.0% | 7.8% | 9.3 | same |

Both models load their vision encoder (mmproj) and work with the base64 `image_url` input.
llama-server caps images at 2116 tokens by default (`--image-max-tokens`), which helps explain
why render sizes above 2048 px add time without improving accuracy.

## Decisions

| | Model | Render size | Min RAM | Download |
|---|---|---|---|---|
| **Standard** | Qwen3-VL 8B Instruct | 2048 px | 16 GB | 5.8 GB |
| **Light** | GLM-OCR | 1536 px | 8 GB | 1.4 GB |

Model files (these values go into the app's model catalogue):

| Tier | URL | Bytes | SHA-256 |
|---|---|---|---|
| Standard | https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF/resolve/main/Qwen3VL-8B-Instruct-Q4_K_M.gguf | 5027784800 | `67d1659bfe71b89d50b45a4ad1a9e5b997e5bb16ce5da66a6a6167abd569e9e2` |
| Standard | https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF/resolve/main/mmproj-Qwen3VL-8B-Instruct-Q8_0.gguf | 752289728 | `c6ba85508d82f42590e6eb77d5340369ab6fecf107a7561d809523d8aa5f3bfd` |
| Light | https://huggingface.co/ggml-org/GLM-OCR-GGUF/resolve/main/GLM-OCR-Q8_0.gguf | 950433408 | `45bc244a6446aff850521dc41f18bc8d7105ad5f0c2c8c28af04e7cc4f4d50b1` |
| Light | https://huggingface.co/ggml-org/GLM-OCR-GGUF/resolve/main/mmproj-GLM-OCR-Q8_0.gguf | 484403648 | `9c4b58e33e316ed142eb5dcb41abec3844d3e6e5dc361ffb782c3fa9d175141f` |

- **Minimum RAM:** Standard ran comfortably on the 16 GB test machine. Light's 8 GB still needs confirming on a real 8 GB machine.
- **llama.cpp:** pin `b13544`. Its release includes `macos-arm64`, `win-vulkan-x64` and `ubuntu-vulkan-x64` builds.
- **Server flags:** `-m <model> --mmproj <mmproj> -c 8192 --host 127.0.0.1 --port <free port>`; request `temperature: 0`.
- **Thinking:** not applicable, because neither chosen model is a thinking model. qwen3.5 was not chosen.
- **Python CLI:** keep `qwen3-vl:8b-instruct` as the default. No change.

## Open item

The Standard pick is provisional for **cursive**. qwen3.5 might do better there (it scored higher on
the WildHandBench handwriting benchmark). To check, add a cursive page to `eval/pages/` with
"cursive" in the filename, write its ground truth, and re-run `tools/eval_models.py`.
