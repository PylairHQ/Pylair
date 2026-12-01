# Spike i0 - llama-server en binary unit

Preuve pour la decision 0016 : une app Pylair qui embarque `llama-server`
(ggml-org/llama.cpp, release **b12655**) comme binary units (decision 0014),
telecharge un GGUF via le model manager (0009) au premier lancement, et
stream des completions a travers le bridge avec annulation.

## Units

| Unit | Contenu | Cibles |
|---|---|---|
| `llama-server` | CPU win/linux, Metal macOS arm64, CPU macOS x64 | les 4 triples |
| `llama-server-vulkan` | build Vulkan | win + linux x64 |
| `llama-server-cuda` | bin + cudart fusionnes | win + linux x64 |

Chaque archive upstream est epinglee en sha256 (dans `pyproject.toml`, ou
dans `scripts/prepare-units.mjs` pour les archives fusionnees et le deb
`libgomp1`).

## Workflow

```sh
node scripts/prepare-units.mjs            # retire les units sans target hote ;
                                          # assemble .cuda-unit (win) et
                                          # .linux-units (libgomp inclus)
node scripts/prepare-units.mjs --no-cuda  # configuration par defaut :
                                          # retire llama-server-cuda
pnpm install && uv sync
pnpm exec pylair build                    # ou: pnpm exec pylair dev
```

`prepare-units.mjs` est requis : 0014 exige une source par target pour
chaque binary declare, et Vulkan/CUDA n'ont pas de cible macOS. Sur linux
il assemble chaque unit (archive upstream + `libgomp.so.1` epinglee +
rpath `$ORIGIN` patchelf) ; sur Windows il fusionne les deux archives
CUDA (~750 MB). Les units linux et cuda produisent un manifest sha256
par fichier.

## Backend

`backend/app.py` demarre le serveur en `@on_startup` : port aleatoire sur
127.0.0.1, `--api-key` aleatoire par session, attente sur `/health`,
readiness `app.component`, selection Vulkan puis CPU (`I0_LLAMA_BACKEND`
pour forcer `cpu`/`vulkan`/`cuda`). `llama_complete` stream le SSE de
`/completion` ; l'annulation ferme la requete httpx. Le process meurt avec
le runtime (containment 0003 + terminate a atexit).

## Self-test

`PYLAIR_SELF_TEST_WEBVIEW=1` : attend le backend, verifie un vrai stream
(>=1 chunk), mesure le premier token, prouve l'annulation, et imprime
`webview-self-test: {...}` avec les mesures (variant choisi, tentatives,
devices vus par `--list-devices`).
