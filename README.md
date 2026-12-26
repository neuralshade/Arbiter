# Arbiter — terminal assíncrono com arbitragem de concorrência

Protótipo de um **Terminal Assíncrono** com arbitragem de concorrência em Rust (Linux).
Executa múltiplos comandos em **paralelo por padrão**, serializando apenas onde há **precedência causal** (`precedence`) ou **conflito de recurso** (`exclusion`), com modelo **plan-then-run**, isolamento por **PTY + process group (`setsid`/`killpg`)**, política de autoridade (`human` vs `agent`), observador leve de escritas e dois front-ends sobre o mesmo núcleo (**CLI/TUI** e **servidor MCP**).

**Instalar** (requer Linux e Rust/Cargo):

```bash
curl -fsSL https://raw.githubusercontent.com/neuralshade/Arbiter/main/install.sh | bash
```

[GitHub](https://github.com/neuralshade/Arbiter) · [Contato (Issues)](https://github.com/neuralshade/Arbiter/issues) · [Licença MIT](LICENSE)

## Benchmarks comparativos

Os tempos abaixo foram publicados antes da migração para Rust. O [site](site/index.html) traz medições posteriores em Rust com o perfil `release`.

Comparação em tempo real entre execução sequencial (`./script.sh`), paralelismo ingênuo (`xargs -P16`) e o **Arbiter**, em testes rodados em sequência isolada. Escala normalizada por cenário — menor é melhor.

### Lote de 600 comandos em 150 diretórios aleatórios

```text
./script.sh            ████████████████████████████ 69.97 s
arbiter CLI            █                            3.10 s (22.59x)
```

### Nível 1 · 40 leituras independentes (sem conflito)

```text
sequencial             ████████████████████████████ 2.58 s · OK
paralelo ingênuo P16   ███                          0.24 s · OK
arbiter                ███                          0.24 s · OK
```

### Nível 2 · Precedência (`cargo build → cargo test` + 16 livres)

```text
sequencial             ████████████████████████████ 2.08 s · OK
paralelo ingênuo P16   ███                          0.25 s · QUEBROU
arbiter                ████                         0.27 s · OK
```

### Nível 3 · Conflito de escrita (15 no mesmo arquivo + 15 livres)

```text
sequencial             ████████████████████████████ 1.64 s · 15/15
paralelo ingênuo P16   ███                          0.18 s · 2/15
arbiter                ████████████                 0.69 s · 15/15
```

### Fluxo misto · `apt update → apt upgrade` + `cargo test` + `npm run lint`

```text
sequencial             ████████████████████████████ 4.02 s
arbiter                ██████████████               2.01 s (2.00x)
```

### Plano antes da execução

Saída real de `arbiter plan` (detalhes no "Uso rápido" abaixo):

```text
PLAN · 4 commands · 3 simultaneous, 1 waiting
[00:00 ────] [j1] sudo apt update    · apt-lists
[ ⏳ wait  ] [j2] sudo apt upgrade   ⚠ precedence
[00:00 ────] [j3] cargo test         · fs:./target
[00:00 ────] [j4] npm run lint       · fs:./src
```

### Proteções validadas (Níveis 4 e 5)

- **Fallback `generic`:** 10 scripts desconhecidos sem anotação protegidos em `0.47 s` (`10/10` intactos).
- **Inferência automática:** 2.000 comandos sem `--resources` separaram 1.950 livres e serializaram só os 50 de `shared.log`.
- **Política MCP (agente):** tentativa de paralelizar `dpkg` retornou `CRITICAL_RESOURCE_LOCKED`.

## Benchmarks internos de planejamento

### Construção do grafo

O planejador indexa os comandos por recurso e separa leituras, escritas e recursos que exigem serialização. Cada conflito guarda o destino e o identificador do recurso. Para cada regra de precedência, o planejador procura as origens e só avalia destinos depois da primeira origem encontrada. A mesclagem percorre os pares na ordem de envio e dá prioridade à primeira regra de precedência aplicável. Só as exclusões restantes recebem uma cópia dos nomes dos recursos.

O [benchmark de construção](benches/graph_construction.rs) compara a varredura de todos os pares (`original`) com a implementação usada pela CLI e pelo MCP (`production`). A varredura original é compilada apenas nos testes e com a opção `bench-internals`. Os cenários incluem lotes pequenos, comandos independentes, pares disjuntos, recursos compartilhados e regras de precedência. Para restringir a execução, use por exemplo `--case pairs --jobs 50` após `--`.

```bash
cargo bench --locked --features bench-internals --bench graph_construction -- --repeat 4 > construction.csv
```

Cada amostra roda em um processo separado, sem executar os comandos. O benchmark alterna a ordem dos métodos e compara os identificadores, a ordem dos comandos, o mapa de nós e todos os campos das arestas após a medição. O CSV registra o tempo de construção em nanossegundos e, no Linux, o pico de memória residente em KiB.

### Custo de um grafo denso

O [benchmark de grafos densos](benches/dense_graph.rs) inclui a construção direta (`known`), que reserva espaço para os `n(n-1)/2` pares e já conhece o tipo, o motivo e os recursos de cada aresta. Os cenários incluem um ou quatro recursos compartilhados e um lote de comandos `cargo build` seguido de comandos `cargo test`. No cenário só de precedência, uma regra sintética permite comparar a construção direta com o algoritmo de produção sem alterar as regras da aplicação.

```bash
cargo bench --locked --features bench-internals --bench dense_graph -- --jobs 1000 --repeat 6 > dense.csv
```

Em grafos completos, o número de arestas cresce quadraticamente. Vários recursos em conflito no mesmo par também aumentam o espaço temporário. Reserve mais de 1 GiB de memória livre para o cenário de 2.000 tarefas com quatro recursos. O CSV inclui a memória residente antes e depois da construção e o pico do processo no Linux.

### Etapas do planejamento

O [benchmark do grafo](benches/graph_planning.rs) mede o custo de cada etapa do planejamento dentro do Arbiter. Os sete cenários usam comandos sintéticos e recursos explícitos, sem executar os comandos nem comparar programas externos.

```bash
cargo bench --bench graph_planning -- --repeat 3 > graph.csv
```

O CSV contém uma linha por cenário e repetição, com tempos em microssegundos e pico de memória em KiB no Linux. A formatação do plano inclui uma nova ordenação topológica. A coluna `audit_scan_us` mede apenas a busca das arestas de cada comando.

## Instalação (desenvolvimento, a partir do código-fonte)

```bash
cargo build --release
cargo install --path .
```

## Uso rápido (CLI)

```bash
# 1. Apenas inspecionar o plano (não executa)
arbiter plan "sudo apt update" "sudo apt upgrade -y" "cargo test" "npm run lint"

# 2. Planejar, confirmar ambiguidades (se houver) e executar
arbiter run "cargo test" "npm run lint"

# 3. Pular confirmação interativa ou ler de arquivo/stdin
arbiter run --yes --jobs 4 --file batch.txt
printf "echo a --resources=cpu\necho b --resources=cpu\n" | arbiter run --yes

# 4. Abrir interface TUI (Ratatui)
arbiter run --tui "cargo test" "npm run lint"

# 5. Consultar status, logs de um job e trilha de auditoria
arbiter status
arbiter logs j1
arbiter audit --limit 20
```

## Uso como Servidor MCP (Agentes de IA)

Inicie o servidor MCP (stdio):

```bash
arbiter-mcp
```

Ferramentas expostas (JSON não-interativo):
- `plan_commands(commands, cwd?)` — retorna o grafo (`nodes`, `edges`), plano textual e conflitos.
- `run_batch(commands, decisions?, actor="agent", jobs?, cwd?)` — valida decisões contra a política (`PRECEDENCE_LOCKED`, `CRITICAL_RESOURCE_LOCKED`, `POLICY_DENIED`, `REASON_REQUIRED`), executa e retorna resumo, logs por job e `audit_ids`.
- `get_status()` — status dos jobs da última execução.
- `get_logs(job_id)` — linhas de saída do job.
- `get_audit(limit?)` — últimos registros de `~/.local/state/arbiter/audit.jsonl`.

### Trecho pronto para `AGENTS.md` / `CLAUDE.md`

```markdown
## Execução de comandos com Arbiter (MCP)
- Antes de rodar múltiplos comandos via `run_batch`, SEMPRE chame `plan_commands` primeiro para inspecionar arestas de `precedence` e `exclusion`.
- Nunca tente contornar arestas de `precedence` nem paralelizar recursos críticos (`dpkg`, `apt-lists`).
- Ao enviar `decisions` em `run_batch`, forneça sempre um `reason` claro e objetivo.
- NUNCA passe `permanent=true` — decisões permanentes em `profiles.toml` / `async.toml` exigem `actor="human"`.
```

## Testes

```bash
cargo test
```

## Suposições adotadas no protótipo
- `npm run lint` é classificado com leitura em `fs:./src` (sem escrita), permitindo paralelismo imediato com `cargo test` (`fs:./target`, `cpu`) e `apt update` (`apt-lists`).
- Comandos desconhecidos (`generic`) serializam conservadoramente em `fs:<cwd>` até receberem `--resources=...` ou regra explícita em `async.toml`.

## Arquitetura dos módulos

- `src/parser.rs` — tokenização POSIX, `VAR=val`, `sudo`, `--resources=...`, redirecionamentos e fallback `/bin/sh -c`.
- `src/resources.rs` — classificação por perfil, inferência automática de caminhos/redirecionamentos e granularidade de recursos.
- `src/graph.rs` — construção do grafo, arestas `precedence`/`exclusion`, `topo_sort` e plano Gantt.
- `src/scheduler.rs` — `tokio` + `libc::openpty` + `setsid` + `AsyncFd` + `killpg`.
- `src/policy.rs` — leitura/escrita TOML (`~/.config/arbiter/profiles.toml` e `./async.toml`) e regras de autoridade.
- `src/audit.rs` — log JSONL em `~/.local/state/arbiter/audit.jsonl`.
- `src/observer.rs` — snapshot de `mtime_ns`/`size` em `writes` declarados e detecção de colisão.
- `src/cli.rs` e `src/tui.rs` — CLI (`clap`) + TUI (`ratatui` + `crossterm`).
- `src/mcp_server.rs` e `src/bin/arbiter_mcp.rs` — servidor MCP JSON-RPC 2.0 sobre stdio.
