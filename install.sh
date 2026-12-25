#!/usr/bin/env bash
set -euo pipefail

REPO_URL="${ARBITER_REPO_URL:-https://github.com/neuralshade/Arbiter.git}"
INSTALL_DIR="${ARBITER_INSTALL_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/arbiter}"
BIN_DIR="${HOME}/.local/bin"

command -v python3 >/dev/null 2>&1 || { echo "Erro: python3 não encontrado (requer Python 3.11+)." >&2; exit 1; }
python3 -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' \
  || { echo "Erro: Arbiter requer Python 3.11+ (encontrado: $(python3 --version))." >&2; exit 1; }
command -v git >/dev/null 2>&1 || { echo "Erro: git não encontrado." >&2; exit 1; }

if [ -d "$INSTALL_DIR/.git" ]; then
  echo "Atualizando Arbiter em $INSTALL_DIR ..."
  git -C "$INSTALL_DIR" pull --ff-only
else
  echo "Clonando Arbiter para $INSTALL_DIR ..."
  git clone --depth 1 "$REPO_URL" "$INSTALL_DIR"
fi

if [ ! -x "$INSTALL_DIR/.venv/bin/python" ]; then
  python3 -m venv "$INSTALL_DIR/.venv"
fi

"$INSTALL_DIR/.venv/bin/pip" install --quiet --upgrade pip
"$INSTALL_DIR/.venv/bin/pip" install --quiet "$INSTALL_DIR"

mkdir -p "$BIN_DIR"
ln -sf "$INSTALL_DIR/.venv/bin/arbiter" "$BIN_DIR/arbiter"
ln -sf "$INSTALL_DIR/.venv/bin/arbiter-mcp" "$BIN_DIR/arbiter-mcp"

echo "Arbiter instalado."
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "Nota: adicione $BIN_DIR ao seu PATH para usar 'arbiter' diretamente." ;;
esac
