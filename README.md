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

### Custo de um grafo denso

O [benchmark de grafos densos](benches/dense_graph.rs) compara o planejador original, o Lazy Indexed, a variante Carry e a construção direta com todas as arestas conhecidas de antemão. A construção direta reserva espaço para os `n(n-1)/2` pares e já conhece o tipo, o motivo e os recursos de cada aresta.

Os casos incluem um ou quatro recursos compartilhados e uma sequência de `cargo build` seguida de `cargo test` em que a precedência prevalece entre os grupos. O caso só de precedência usa uma regra sintética e compara Lazy Indexed, Carry e construção direta. O benchmark alterna a ordem dos métodos e verifica cada aresta após a medição.

```bash
cargo bench --locked --features bench-internals --bench dense_graph -- --jobs 1000 --repeat 4 > dense.csv
```

Cada amostra roda em um processo separado. No Linux, o CSV inclui a memória residente antes e depois da construção e o pico do processo em KiB. Com 2.000 tarefas e quatro recursos compartilhados, o pico pode ultrapassar 1 GiB.

### Etapas do planejamento

O [benchmark do grafo](benches/graph_planning.rs) mede o custo de cada etapa do planejamento dentro do Arbiter. Os sete cenários usam comandos sintéticos e recursos explícitos, sem executar os comandos nem comparar programas externos.

```bash
cargo bench --bench graph_planning -- --repeat 3 > graph.csv
```

O CSV contém uma linha por cenário e repetição, com tempos em microssegundos e pico de memória em KiB no Linux. A formatação do plano inclui uma nova ordenação topológica. A coluna `audit_scan_us` mede apenas a busca das arestas de cada comando.

### Conflitos de recursos sem precedência

O [experimento de conflitos](benches/resource_conflicts.rs) compara a varredura de todos os pares com um índice de comandos por recurso. As duas variantes recebem os mesmos nós já classificados e aplicam o mesmo teste de conflito. O tempo inclui a construção do índice na variante indexada. O planejador normal valida os cenários fora da medição. O experimento rejeita qualquer aresta de precedência ou diferença no conteúdo ou na ordem das arestas.

```bash
cargo bench --bench resource_conflicts -- --repeat 5 > conflicts.csv
```

Cada linha registra uma medição em nanossegundos após o aquecimento. Na variante indexada, `pair_visits` conta uma visita por recurso compartilhado, `unique_candidates` conta os pares distintos examinados e `edges` conta as arestas geradas.

### Precedência após conflitos de recursos

O [experimento de precedência](benches/precedence.rs) compara a construção completa do grafo em quatro variantes. A aplicação continua usando a primeira.

- **Padrão** verifica a precedência antes dos conflitos em cada par.
- **Skip** indexa leitores, escritores e recursos serializados, cria as exclusões e verifica a precedência apenas nos pares restantes.
- **Replace** usa o mesmo índice e verifica a precedência em todos os pares. Quando as duas regras se aplicam, a aresta de precedência substitui a exclusão.
- **Deferred** guarda apenas os índices dos candidatos e referências aos nomes das regras correspondentes. A mesclagem escolhe o tipo de cada aresta antes de construir o objeto `Edge`, dando prioridade à precedência.

```bash
cargo bench --features bench-internals --bench precedence -- --repeat 8 > precedence.csv
```

A opção `bench-internals` expõe as rotinas compartilhadas para o benchmark. A cada quatro repetições, cada variante ocupa cada posição uma vez. O benchmark valida a ordem e os campos de todas as arestas após a medição. Apenas Skip admite diferenças nas arestas em que as duas regras se aplicam.

Os tempos totais em nanossegundos são `baseline_ns`, `total_ns` (Skip), `replace_total_ns` e `deferred_total_ns`. Em Deferred, a coluna `deferred_merge_ns` inclui a criação das arestas finais. A diferença entre `replace_edges_built` e `deferred_edges_built` indica quantos objetos `Edge` deixaram de ser criados.

### Avaliação das regras de precedência

O [experimento de correspondência de regras](benches/rule_matching.rs) mantém o índice de recursos e a criação adiada das arestas de Deferred. Ele varia apenas a descoberta de precedências.

- **Deferred** aplica as regras na ordem original a cada par de comandos.
- **Cached** guarda os resultados booleanos por regra e comando e consulta as tabelas para cada par.
- **Indexed** guarda os índices dos comandos que satisfazem cada predicado. Para cada origem, percorre apenas os destinos correspondentes que vêm depois dela. A ordenação estável mantém a prioridade da primeira regra aplicável.

Cached e Indexed avaliam os dois predicados de cada regra para todos os comandos, inclusive quando não há origens ou destinos. As tabelas duram uma construção do grafo.

```bash
cargo bench --locked --features bench-internals --bench rule_matching -- --repeat 6 > rules.csv
```

Cada medição roda em um processo separado. O processo principal compara os nós e as arestas com o planejador padrão e calcula os contadores de operações fora da medição. A coluna `prepare_ns` inclui a criação das tabelas, `discovery_ns` inclui a busca e o descarte das tabelas e `total_ns` cobre a construção completa. No Linux, `peak_kib` registra o pico de memória residente do processo antes de serializar o grafo. Use `--case reversed` após `--` para selecionar um cenário.

### Avaliação sob demanda dos destinos

Com `--lazy`, o mesmo benchmark compara o planejador padrão (`original`), Indexed e Indexed com avaliação sob demanda (`lazy`). Na última variante, cada regra avalia todas as origens. Se houver uma origem, a busca por destinos começa logo depois da primeira origem encontrada. Sem origens, nenhum destino é avaliado.

```bash
cargo bench --locked --features bench-internals --bench rule_matching -- --lazy --repeat 6 > lazy.csv
```

O cenário `late-src` coloca a única origem na penúltima posição. A coluna `dst_calls` indica as avaliações de destino feitas por cada estratégia. Já `dst_hits` conta todos os destinos possíveis, inclusive os que a avaliação sob demanda pode ignorar. O planejador padrão intercala as etapas de construção, por isso o CSV registra só o tempo total para ele.

### Reutilização dos conflitos descobertos

Com `--carry`, o benchmark compara o planejador padrão, Lazy Indexed e Carry. As duas variantes indexadas usam as mesmas regras de precedência. Lazy Indexed guarda os pares e recalcula a interseção dos recursos ao criar cada exclusão. Carry guarda o destino e o identificador de cada recurso em conflito. Os identificadores seguem a ordem alfabética das chaves. Ao mesclar os pares, Carry copia os nomes dos recursos somente para as exclusões que permanecem após a verificação de precedência.

```bash
cargo bench --locked --features bench-internals --bench rule_matching -- --carry --repeat 6 > carry.csv
```

Compare `resource_ns` (indexação e ordenação dos conflitos), `materialize_ns` (mesclagem e criação das arestas), `total_ns` e `peak_kib`. Vários recursos em conflito no mesmo par aumentam o espaço temporário usado por Carry.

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
