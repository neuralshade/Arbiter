#!/usr/bin/env bash
set -euo pipefail

REPO_URL="${ARBITER_REPO_URL:-https://github.com/neuralshade/Arbiter.git}"
INSTALL_DIR="${ARBITER_INSTALL_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/arbiter}"
BIN_DIR="${HOME}/.local/bin"

command -v cargo >/dev/null 2>&1 || { echo "Erro: cargo não encontrado (requer Rust/Cargo)." >&2; exit 1; }
command -v git >/dev/null 2>&1 || { echo "Erro: git não encontrado." >&2; exit 1; }

if [ -d "$INSTALL_DIR/.git" ]; then
  echo "Atualizando Arbiter em $INSTALL_DIR ..."
  git -C "$INSTALL_DIR" pull --ff-only
else
  echo "Clonando Arbiter para $INSTALL_DIR ..."
  git clone --depth 1 "$REPO_URL" "$INSTALL_DIR"
fi

echo "Compilando Arbiter (release) ..."
cargo build --release --manifest-path "$INSTALL_DIR/Cargo.toml"

mkdir -p "$BIN_DIR"
ln -sf "$INSTALL_DIR/target/release/arbiter" "$BIN_DIR/arbiter"
ln -sf "$INSTALL_DIR/target/release/arbiter-mcp" "$BIN_DIR/arbiter-mcp"

echo "Arbiter instalado em $BIN_DIR."
case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) echo "Nota: adicione $BIN_DIR ao seu PATH para usar 'arbiter' diretamente." ;;
esac
