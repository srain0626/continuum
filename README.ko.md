# Continuum

[English](README.md) · **한국어**

[![Rust std only](https://img.shields.io/badge/Rust-0_external_crates-0f172a?style=flat-square)](Cargo.toml)
[![Binary size](https://img.shields.io/badge/binary-%3C_1_MB-16a34a?style=flat-square)](#)
[![MCP budget](https://img.shields.io/badge/MCP-5_tools_%3C_550_tok-0ea5e9?style=flat-square)](#)
[![License: MIT](https://img.shields.io/badge/license-MIT-16a34a?style=flat-square)](LICENSE)

짧은 컨텍스트(`16K~49K`) LLM([Ferrum](https://github.com/srain0626/ferrum), llama.cpp, vLLM, OpenCode v2 등 OpenAI 호환 백엔드)으로 **장기 프로젝트를 기억 소실·압축 열화·기본 컨텍스트 비대화 없이** 수행하기 위한 순수 Rust(외부 크레이트 `0`개) 4계층 메모리, 비재귀 Depth-1 컨텍스트 컴파일러, 초경량 5종 MCP 서버 및 클린룸 에피소드 러너입니다.

---

## 3대 실패 모드 방지 원리

1. **과도한 압축으로 인한 기억 소실 방지 (`Evidence Vault` + `Dead-End Registry`)**
   - 긴 빌드 로그/도구 출력은 SHA-256 앞 12자리 ID로 `.continuum/vault/<id>.txt`에 원문 보존하고 컨텍스트에는 1줄 포인터(`[ev:<id> | ... — recall with ctm_recall]`)만 남깁니다.
   - 실패한 접근(`dead_end`)을 1급 레코드로 분리 저장해 같은 파일 재접근 시 우선 경고합니다.
   - `decision`/`fact` 기록 시 대상 파일의 SHA-256 해시를 저장해 코드가 바뀌면 `[STALE: ...]` 태그를 자동 부착합니다.
2. **반복 압축으로 인한 품질 저하 방지 (비재귀 Depth-1 재컴파일)**
   - 이전 요약문을 다음 요약의 입력으로 절대 사용하지 않습니다.
   - 컴팩션 시 원본 턴을 `.continuum/episodes/ep-XXXX.jsonl`에 WAL 백업한 뒤, 정본(`anchor.json` + `tasks.json` + `state_view.json`)에서 `.continuum/packet.current.md`를 매번 **깊이 1**로 결정론적 재컴파일합니다.
3. **기본 컨텍스트 비대화 방지 (하드 캡 & 초경량 MCP 5종)**
   - 기본 프로파일(`16k`) 기준 `L0 Anchor <= 800 tok` (전역 불변식 최대 `12`개), 컴파일 패킷 `<= 1,400 tok`을 강제합니다. 정원 초과 시 전역 추가를 거부하고 `supersedes` 교체 또는 파일 경로 `scope` 지정(`L2`, `0 L0 tok`) 강등을 안내합니다.
   - MCP 도구는 `ctm_status`, `ctm_record`, `ctm_scope`, `ctm_recall`, `ctm_checkpoint` 딱 5종(`tools/list` 직렬화 `< 2,200 B`)만 노출합니다.

---

## 원커맨드 설치

### Windows (PowerShell 5.1+)
```powershell
irm https://raw.githubusercontent.com/srain0626/continuum/main/install.ps1 | iex
```

### Linux / macOS
```sh
curl -fsSL https://raw.githubusercontent.com/srain0626/continuum/main/install.sh | sh
```

### 로컬 클론 설치
```powershell
git clone https://github.com/srain0626/continuum.git
cd continuum
.\install.ps1        # Windows
# ./install.sh       # Linux / macOS
```

설치 스크립트는 다음 작업을 자동으로 수행합니다:
- `< 1 MB` 단일 `continuum` 바이너리와 단축 별칭 `ctm`을 `%LOCALAPPDATA%\Continuum\bin`(Windows) 또는 `~/.local/share/continuum/bin` + `~/.local/bin` 심볼릭 링크(Linux/macOS)에 설치하고 사용자 `PATH`에 멱등 등록합니다.
- `~/.config/opencode`가 존재하면(또는 `--with-opencode` 지정 시) 기존 `providers`/`mcp`/`agents` 설정을 그대로 보존한 채 `mcp.servers.continuum`, `tool_output`/`compaction` 기본값, `continuum` 에이전트 및 내장 OpenCode v2 플러그인(`~/.config/opencode/plugins/continuum/`)을 자동 설정합니다.

주요 옵션: `--no-path`, `--no-opencode`, `--with-opencode`, `--install-dir DIR`, `--api-base URL`

---

## 빠른 시작

```powershell
# 1. 프로젝트 초기화 (기본 프로파일: 16k | 32k | 49k)
ctm init --workspace . --goal "프로젝트 목표" --profile 16k

# 2. 설치 상태, OpenCode 연동, MCP 예산, 백엔드 연결 점검
ctm doctor

# 3. 전역 불변식(L0) / 범위 지정 결정(L2) / 실패 이력(Dead-End) / 태스크 등록
ctm record --kind invariant --text "외부 크레이트 0개 유지"
ctm record --kind decision --scope src/server.rs --text "HTTP/1.1 keep-alive 사용" --why "지연 단축"
ctm record --kind dead_end --scope src/server.rs --text "UDP 프레이밍 폐기" --why "루프백 패킷 드롭"
ctm record --kind task --task-id T1 --title "파서 구현" --scope src/parser.rs --verify-cmd "cargo test" --text "RFC 준수 파서 작성"

# 4. 상태/예산 확인, 경로 스코프 경고 조회 및 Vault 원문 회상
ctm status
ctm scope src/server.rs
ctm recall --ev <12자리_id> --lines 120..150

# 5. 검증 게이트 통과 체크포인트 (verify_cmd 실패 시 done 전환 거부)
ctm checkpoint --task-id T1 --summary "파서 완료" --done

# 6. 자율 클린룸 에피소드 러너 (기본: FERRUM_API_BASE 또는 http://127.0.0.1:8080/v1)
ctm run --workspace . --worker ferrum --api-base http://127.0.0.1:8080/v1 --model qwen4-35b
# 또는 OpenCode 헤드리스 워커:
ctm run --workspace . --worker opencode
```

### OpenCode v2 사용
```powershell
opencode --agent continuum
```

---

## 프로파일별 예산

| 프로파일 | 윈도우 | L0 상한 | 패킷 상한 | Vault 치환 워터마크 | 재컴파일 워터마크 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `16k` (기본) | `16,384` | `800 tok` | `1,400 tok` | `9,500 tok` | `12,000 tok` |
| `32k` | `32,768` | `800 tok` | `1,800 tok` | `20,500 tok` | `24,500 tok` |
| `49k` | `49,152` | `800 tok` | `2,200 tok` | `30,000 tok` | `36,000 tok` |

## 제거 및 빌드/테스트

```powershell
# 제거 (프로젝트 .continuum/ 데이터는 보존)
continuum uninstall --remove-opencode

# 로컬 테스트 & 릴리즈 빌드
cargo test
cargo build --release
```

## 라이선스
[MIT](LICENSE)
