![serena-rs](assets/banner.svg)

# serena-rs

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
![Rust](https://img.shields.io/badge/Rust-1.88%2B-orange?logo=rust&logoColor=white)
![MCP](https://img.shields.io/badge/MCP-stdio-6366f1)
![Tests](https://img.shields.io/badge/tests-62%20birim%20%C2%B7%2033%20u%C3%A7tan%20uca-brightgreen)

LSP (dil sunucusu) üzerinden çalışan, tek binary'lik anlamsal kod araç seti ve MCP (Model Context Protocol) sunucusu. Editörler ve kod ajanları stdio üzerinden JSON-RPC ile bağlanır; dosya okuma, sembol arama, referans bulma, sembol düzenleme, çoklu dosya değiştirme, bellek ve komut çalıştırma araçlarını tek çatı altında sunar.

Satır numaraları 0 tabanlıdır; semboller `Sinif/metot` biçiminde `/` ayraçlı isim yollarıyla adreslenir; `relative_path` proje köküne göredir. Proje ayarları ve bellekler Serena ile uyumludur (`.serena/project.yml`, `.serena/memories/`).

## Öne çıkanlar

- **Tek binary:** Dil sunucuları dışında bağımlılık yok; `cargo build --release` sonrası ~3,5 MB tek çalıştırılabilir dosya.
- **30 MCP aracı:** Sembol gezintisi, referans/uygulama/tip hiyerarşisi, sembol düzenleme, regex arama-değiştirme, bellek yönetimi ve kabuk.
- **Kalıcı sıcak daemon:** Aynı proje için yeni oturumlar dil sunucusunu ve hafızayı yeniden başlatmaz; ikinci oturumda ilk referans ~4 ms.
- **Disk sembol hafızası:** Dosya değişikliği (mtime + boyut) denetimiyle semboller kalıcı saklanır; arka planda ön yükleme yapılır.
- **Hızlı ve dayanıklı LSP katmanı:** Rust-analyzer için hazır olma sinyali beklenir, ölen sunucu otomatik yeniden başlatılır, geçici sunucu iptalleri yeniden denenir, tanılama pull/push yarışı yönetilir.
- **Güvenli çalışma alanı:** Proje kökü dışına çıkan yollar, symlink kaçışları, bellek yolu kaçışları ve workspace edit sınırları denetlenir.

## Hız karşılaştırması

Rust projesi (20 `.rs` dosyası), aynı makinede orijinal Serena 2.1.0 ile 3 tekrarlı medyan:

| Senaryo | serena-rs | Serena 2.1.0 |
|---|---:|---:|
| Süreç + initialize + tools/list | 4 ms | 988 ms |
| Sıcak `get_symbols_overview` | 0,3 ms | 101 ms |
| Sıcak `find_symbol` (proje / tek dosya) | 1-1,4 ms / 0,2 ms | 106-109 ms / 102 ms |
| Sıcak `find_referencing_symbols` | 4 ms | 136 ms |
| `search_for_pattern` | 90 ms | 286 ms |
| `find_file` | 4 ms | 107 ms |
| `replace_in_files` (dry-run) | 28 ms | 225 ms |
| Yeni oturumda daemon ile ilk referans | ~4 ms | — |

Soğuk ilk çağrı her iki tarafta da dil sunucusunun ilk yüklenmesini beklediği için ~4-5 saniyedir; kalıcı daemon ve disk hafızası sonraki oturumlarda bu maliyeti ortadan kaldırır.

## Kurulum

```bash
git clone https://github.com/zehedisode/serena-rs.git
cd serena-rs
cargo build --release
```

Binary: `target/release/serena-rs`. Rust 1.88 veya üzeri gerekir.

Dil sunucuları binary'ye gömülü değildir; kullanacağınız dilin sunucusunu PATH'e kurun. Her sunucu için `SERENA_RS_<ANAHTAR>_BIN` ortam değişkeniyle tam yol da verilebilir.

| Dil | Sunucu (PATH'te aranır) | Kurulum örneği | Ortam değişkeni |
| --- | --- | --- | --- |
| Rust | `rust-analyzer` | `rustup component add rust-analyzer` | `SERENA_RS_RUST_BIN` |
| TypeScript / JavaScript | `typescript-language-server` | `npm install -g typescript typescript-language-server` | `SERENA_RS_TYPESCRIPT_BIN` |
| Python | `jedi-language-server`, `basedpyright-langserver` veya `pyright-langserver` | `pip install jedi-language-server` | `SERENA_RS_PYTHON_BIN` |
| Go | `gopls` | `go install golang.org/x/tools/gopls@latest` | `SERENA_RS_GO_BIN` |
| C / C++ | `clangd` | `apt install clangd` | `SERENA_RS_CPP_BIN` |
| Ruby | `ruby-lsp` veya `solargraph` | `gem install ruby-lsp` | `SERENA_RS_RUBY_BIN` |
| Bash | `bash-language-server` | `npm install -g bash-language-server` | `SERENA_RS_BASH_BIN` |

Java desteği yoktur.

## MCP istemci yapılandırması

```json
{
  "mcpServers": {
    "serena": {
      "command": "/tam/yol/serena-rs",
      "args": ["start-mcp-server", "--project", "/tam/yol/proje"]
    }
  }
}
```

`--project-from-cwd` geçerli dizini kullanır; `-p` / `--project=` da kabul edilir. Sunucu stdio üzerinden satır başına bir JSON-RPC mesajı konuşur. Hata ayıklama için `SERENA_RS_LOG=1` dil sunucusu stderr'ini sunucunun stderr'ine aktarır.

## Araçlar (30)

| Grup | Araçlar |
| --- | --- |
| Proje / oturum | `activate_project`, `get_current_config`, `initial_instructions`, `onboarding` |
| Dosya ve arama | `read_file`, `create_text_file`, `list_dir`, `find_file`, `search_for_pattern`, `replace_content`, `replace_in_files` (dry-run + `occurrence_ids`) |
| Semboller | `get_symbols_overview`, `find_symbol`, `find_referencing_symbols`, `find_implementations`, `find_type_hierarchy`, `find_declaration`, `get_diagnostics_for_file` |
| Sembol düzenleme | `replace_symbol_body`, `insert_after_symbol`, `insert_before_symbol`, `rename_symbol`, `safe_delete_symbol` |
| Bellek | `write_memory`, `read_memory`, `list_memories`, `delete_memory`, `rename_memory`, `edit_memory` |
| Kabuk | `execute_shell_command` |

## Mimari

```mermaid
flowchart LR
    A[MCP istemcisi] -->|stdio JSON-RPC| B(serena-rs proxy)
    B -->|Unix soketi| D[Proje daemon'u]
    D --> E[Engine + araçlar]
    E --> F[Kalıcı sembol hafızası]
    E --> G[LSP istemcisi]
    G --> H[rust-analyzer]
    G --> I[typescript-language-server]
    G --> J[diğer dil sunucuları]
```

- **Proxy + daemon:** İlk MCP oturumu proje başına arka planda tek bir daemon başlatır; sonraki oturumlar aynı sıcak daemon'a bağlanır. `SERENA_RS_NO_DAEMON=1` ile eski her-süreç-kendi-sunucusu moduna dönülür.
- **Daemon güvenliği:** Soket `$XDG_RUNTIME_DIR/serena-rs/` (yoksa `/tmp/serena-rs-<uid>/`) altında yalnız kullanıcıya ait 0700 dizinde ve 0600 soketle tutulur. Son istemci ayrıldıktan sonra varsayılan 900 saniye boşta kalınca kapanır.
- **Hafıza:** Semboller `SERENA_RS_CACHE_DIR` (yoksa `$XDG_CACHE_HOME/serena-rs` veya `~/.cache/serena-rs`) altında proje başına saklanır. Dizin 0700, dosyalar 0600 izinlidir; symlink kaçışları reddedilir; 32 MiB üstü hafızalar yazılmaz.
- **Arka plan ısıtma:** MCP `initialize` sonrası proje türüne uygun dil sunucusu başlatılır; hazır olunca 400 dosyaya kadar projelerde semboller önceden çekilir.

Paylaşılan daemon'da `activate_project` birden çok oturumu etkilememesi için kapalıdır; proje değiştirmek için hedef projeyle doğrudan başlatın veya `SERENA_RS_NO_DAEMON=1` kullanın. Proje ayarları (`.serena/project.yml` vb.) veya ilgili ortam değişkenleri değişince yeni oturumlar otomatik yeni daemon başlatır. Kalıcı daemon yalnız Unix/Linux/macOS'ta çalışır; Windows'ta doğrudan yerel mod kullanılır.

## Proje ayarları ve bellekler

`.serena/project.yml` (ve varsa `.serena/project.local.yml`, onun değerleri önceliklidir) Serena uyumlu olarak okunur:

- `project_name`, `language_servers` (ör. `rust`, `rust_analyzer`, `typescript`, `python`, `go`, `cpp`, `clangd`, `ruby`, `bash`), `ignored_paths`, `excluded_tools`, `read_only`, `line_ending`, `initial_prompt`
- `read_only_memory_patterns`, `ignored_memory_patterns`

Proje bellekleri `.serena/memories/` altında `.md` dosyaları olarak tutulur; isimler `konu/alt_konu` biçiminde alt klasörlenebilir. `global/` önekli bellekler `~/.serena/memories/global/` altında salt okunurdur (`SERENA_HOME` ile kök değiştirilebilir).

## Ortam değişkenleri

| Değişken | Etki |
| --- | --- |
| `SERENA_RS_<DIL>_BIN` | İlgili dil sunucusunun tam yolu (`RUST`, `TYPESCRIPT`, `PYTHON`, `GO`, `CPP`, `RUBY`, `BASH`) |
| `SERENA_RS_CACHE_DIR` | Kalıcı sembol hafızası dizini |
| `SERENA_RS_NO_WARMUP=1` | Arka plan dil sunucusu başlatma ve ön yüklemeyi kapatır |
| `SERENA_RS_NO_DAEMON=1` | Paylaşılan daemon yerine her süreç kendi sunucusunu kullanır |
| `SERENA_RS_DAEMON_IDLE_SECS` | Daemon'un boşta kapanma süresi (varsayılan 900) |
| `SERENA_RS_LOG=1` | Dil sunucusu stderr ve protokol günlüklerini açar |
| `SERENA_HOME` | `.serena`/global bellek kökü (varsayılan `~/.serena`) |

## Test ve geliştirme

```bash
cargo test
cargo check
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo build --release

# Dil sunucusu varsa uçtan uca duman testleri (yoksa atlar):
python3 scripts/smoke_test.py          # TypeScript
python3 scripts/rust_smoke_test.py     # Rust workspace
python3 scripts/daemon_smoke_test.py   # Kalıcı daemon (Unix, rust-analyzer)

# Sunucular PATH'te değilse:
SERENA_RS_TYPESCRIPT_BIN=/tam/yol/typescript-language-server python3 scripts/smoke_test.py
SERENA_RS_RUST_BIN=/tam/yol/rust-analyzer python3 scripts/rust_smoke_test.py
```

Duman testleri geçici proje üretir, `target/debug/serena-rs` (veya `SERENA_RS_BIN`) binary'sini MCP stdio ile başlatır ve `cargo test` süresini şişirmemek için ayrı çalışır.

### Proje yapısı

```text
src/
  main.rs      CLI, MCP stdio proxy ve gizli daemon başlatıcı
  mcp.rs       MCP JSON-RPC protokolü ve akış yöneticisi
  daemon.rs    Proje başına kalıcı Unix soket daemon'u ve güvenliği
  engine.rs    Araç mantığı, sembol hafızası, arka plan ısıtma
  lsp.rs       LSP istemcisi, dil sunucusu yaşam döngüsü, tanılama
  tools.rs     MCP araç şemaları ve yönlendirme
  symbols.rs   Sembol ağacı ayrıştırma, isim yolu eşleştirme
  fsutil.rs    Yürüme, ignore kuralları, arama, dosya listeleme
  edits.rs     Metin/konum dönüşümleri, workspace edit uygulama
  project.rs   `.serena/project.yml` ve bellek yönetimi
scripts/       TypeScript, Rust ve daemon uçtan uca testleri
```

## Bilinen sınırlar

- Java desteği yoktur.
- Desenler Rust `regex` sözdizimiyle derlenir: Python'daki lookaround (`(?=...)`, `(?<=...)`) ve desen içi geri referanslar desteklenmez. Regex modu DOTALL + MULTILINE çalışır; değiştirme metninde grup geri referansı için `$!1`, `$!2` kullanılır.
- Dil sunucusu `textDocument/declaration` desteklemiyorsa, bildirmiyorsa veya boş/null sonuç döndürürse tanım (`textDocument/definition`) isteğine düşülür; o da boşsa anlaşılır hata verilir.
- `find_implementations` için `textDocument/implementation` desteklenmiyorsa `typeHierarchy/subtypes` denenir; iki yöntem de desteklenmiyorsa net hata döner. Dil sunucusu `textDocument/prepareTypeHierarchy` desteklemiyorsa yalnızca `subtypes` yönü, `textDocument/implementation` sonuçlarıyla (ör. TypeScript) doldurulur; `supertypes` için sunucu hatası döner.
- Push tabanlı tanılamada (`publishDiagnostics`) bildirimlerin sürümü/seq'i takip edilir; hedef sürüme uygun bildirim gelene kadar en fazla 2 saniye beklenir. Pull destekleyen sunucuda istek hata/zaman aşımına düşerse boş sonuç yerine açık hata döner.
- Bir dil sunucusu kurulu değilse ilgili dilin araçları anlaşılır bir kurulum hatası verir; `get_current_config` eksik sunucuyu `not installed` olarak gösterir.
- Dil sunucusu yeni başlatıldıysa veya hâlâ indeksleme yapıyorsa çapraz dosya referans ve yeniden adlandırma sonuçları ilk istekte eksik olabilir; bir süre sonra tekrar deneyin.
- Regex değiştirmede aşırı eşleşme (ambiguous) tespiti yapılmaz; eşleşme sayısı yalnızca `allow_multiple_occurrences` ile denetlenir.
- `line_ending` proje ayarı okunur ancak dosya yazımlarında satır sonu dönüşümü uygulanmaz.
- `language_servers` yapılandırılmış ama hiçbiri desteklenmiyorsa o diller için sembol araçları çalışmaz ve anlaşılır bir hata verir; `get_current_config` ham yapılandırmayı gösterir.
- Rust'ta `impl Score` / `impl<T> Trait for Type` kapsayıcıları için `Score/metot` ve `Type/metot` ad yolları kabul edilir; görünen ad yolu LSP'den geldiği gibi (`impl Score/metot`) kalır.

## Lisans

MIT — ayrıntılar için [LICENSE](LICENSE) dosyasına bakın.
