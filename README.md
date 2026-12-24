# async-term

Protótipo de um **Terminal Assíncrono** com arbitragem de concorrência em Python 3.11+ (Linux).

Executa múltiplos comandos em **paralelo por padrão**, serializando apenas onde há **precedência causal** (`precedence`) ou **conflito de recurso** (`exclusion`), com modelo **plan-then-run**, isolamento por **PTY + process group (`setsid`/`killpg`)**, política de autoridade (`human` vs `agent`), observador leve de escritas e dois front-ends sobre o mesmo núcleo (**CLI/TUI** e **servidor MCP**).

## Instalação

```bash
uv venv .venv
source .venv/bin/activate
uv pip install -e ".[dev]"
```

## Uso rápido (CLI)

```bash
# 1. Apenas inspecionar o plano (não executa)
async-term plan "sudo apt update" "sudo apt upgrade -y" "cargo test" "npm run lint"

# 2. Planejar, confirmar ambiguidades (se houver) e executar
async-term run "cargo test" "npm run lint"

# 3. Pular confirmação interativa ou ler de arquivo/stdin
async-term run --yes --jobs 4 --file batch.txt
printf "echo a --resources=cpu\necho b --resources=cpu\n" | async-term run --yes

# 4. Abrir interface TUI (Textual)
async-term run --tui "cargo test" "npm run lint"

# 5. Consultar status, logs de um job e trilha de auditoria
async-term status
async-term logs j1
async-term audit --limit 20
```

## Uso como Servidor MCP (Agentes de IA)

Inicie o servidor MCP (stdio):

```bash
async-term-mcp
```

Ferramentas expostas (JSON não-interativo):
- `plan_commands(commands, cwd?)` — retorna o grafo (`nodes`, `edges`), plano textual e conflitos.
- `run_batch(commands, decisions?, actor="agent", jobs?, cwd?)` — valida decisões contra a política (`PRECEDENCE_LOCKED`, `CRITICAL_RESOURCE_LOCKED`, `POLICY_DENIED`, `REASON_REQUIRED`), executa e retorna resumo, logs por job e `audit_ids`.
- `get_status()` — status dos jobs da última execução.
- `get_logs(job_id)` — linhas de saída do job.
- `get_audit(limit?)` — últimos registros de `~/.local/state/async-term/audit.jsonl`.

### Trecho pronto para `AGENTS.md` / `CLAUDE.md`

```markdown
## Execução de comandos com async-term (MCP)
- Antes de rodar múltiplos comandos via `run_batch`, SEMPRE chame `plan_commands` primeiro para inspecionar arestas de `precedence` e `exclusion`.
- Nunca tente contornar arestas de `precedence` nem paralelizar recursos críticos (`dpkg`, `apt-lists`).
- Ao enviar `decisions` em `run_batch`, forneça sempre um `reason` claro e objetivo.
- NUNCA passe `permanent=true` — decisões permanentes em `profiles.toml` / `async.toml` exigem `actor="human"`.
```

## Testes e Demonstração

```bash
pytest -v
python examples/demo.py
```

## Suposições adotadas no protótipo
- `npm run lint` é classificado com leitura em `fs:./src` (sem escrita), permitindo paralelismo imediato com `cargo test` (`fs:./target`, `cpu`) e `apt update` (`apt-lists`).
- Comandos desconhecidos (`generic`) serializam conservadoramente em `fs:<cwd>` até receberem `--resources=...` ou regra explícita em `async.toml`.
- `mcp` SDK 2.x renomeou `FastMCP` para `MCPServer`; `mcp_server.py` faz fallback automático para compatibilidade v1/v2.

## Arquitetura dos módulos

- `src/async_term/parser.py` — `shlex.split`, `VAR=val`, `sudo`, `--resources=...`, fallback `/bin/sh -c`.
- `src/async_term/resources.py` — classificação por perfil e granularidade de recursos.
- `src/async_term/graph.py` — construção do grafo, arestas `precedence`/`exclusion`, `topo_sort` e plano Gantt.
- `src/async_term/scheduler.py` — `asyncio` + `pty.openpty()` + `start_new_session=True` + `os.killpg`.
- `src/async_term/policy.py` — leitura/escrita TOML (`~/.config/async-term/profiles.toml` e `./async.toml`) e regras de autoridade.
- `src/async_term/audit.py` — log JSONL em `~/.local/state/async-term/audit.jsonl`.
- `src/async_term/observer.py` — snapshot de `mtime_ns`/`size` em `writes` declarados e detecção de colisão.
- `src/async_term/cli.py` — CLI + TUI (`textual`).
- `src/async_term/mcp_server.py` — servidor MCP não-interativo.
