# serena-rs

LSP (dil sunucusu) üzerinden çalışan, tek binary'lik anlamsal kod araç seti ve MCP (Model Context Protocol) sunucusudur. MCP istemcileri (editörler, ajanlar) stdio üzerinden JSON-RPC ile bağlanır; dosya okuma, sembol arama, referans bulma, sembol düzenleme, dosya içi/çoklu dosya değiştirme, bellek ve komut çalıştırma araçlarını sunar. Satır numaraları 0 tabanlıdır; semboller `Sinif/metot` biçiminde `/` ayraçlı isim yollarıyla adreslenir; `relative_path` proje köküne göredir.

## Desteklenen diller ve dil sunucuları

Dil sunucuları binary'ye gömülü değildir; ilgili sunucunun sistemde kurulu olması gerekir. Her sunucu için `SERENA_RS_<ANAHTAR>_BIN` ortam değişkeniyle tam yol verilebilir.

| Dil | Sunucu (PATH'te aranır) | Ortam değişkeni |
| --- | --- | --- |
| Rust | `rust-analyzer` (`rustup component add rust-analyzer` ile kurulmalı) | `SERENA_RS_RUST_BIN` |
| TypeScript / JavaScript | `typescript-language-server` (`npm install -g typescript typescript-language-server`) | `SERENA_RS_TYPESCRIPT_BIN` |
| Python | `jedi-language-server`, `basedpyright-langserver` veya `pyright-langserver` | `SERENA_RS_PYTHON_BIN` |
| Go | `gopls` | `SERENA_RS_GO_BIN` |
| C / C++ | `clangd` | `SERENA_RS_CPP_BIN` |
| Ruby | `ruby-lsp` veya `solargraph` | `SERENA_RS_RUBY_BIN` |
| Bash | `bash-language-server` | `SERENA_RS_BASH_BIN` |

## Proje ayarları ve bellekler

Aktif proje `--project <yol>` ile (veya geçerli dizinle) seçilir; çalışırken `activate_project` ile değiştirilebilir. `.serena/project.yml` (ve varsa `.serena/project.local.yml`, onun değerleri önceliklidir) Serena uyumlu olarak okunur:

- `project_name`, `language_servers` (ör. `typescript`, `rust`, `python`, `go`, `cpp`, `ruby`, `bash`), `ignored_paths`, `excluded_tools`, `read_only`, `line_ending`, `initial_prompt`
- `read_only_memory_patterns`, `ignored_memory_patterns`

Proje bellekleri `.serena/memories/` altında `.md` dosyaları olarak tutulur; isimler `konu/alt_konu` biçiminde alt klasörlenebilir. `global/` önekli bellekler `~/.serena/memories/global/` altında salt okunurdur (`SERENA_HOME` ile kök değiştirilebilir). Bellek araçları: `write_memory`, `read_memory`, `list_memories`, `edit_memory`, `rename_memory`, `delete_memory`.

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

## Hız karşılaştırması

Rust projesi (20 `.rs` dosyası), aynı makinede orijinal Serena 2.1.0 ile 3 tekrarlı medyan:

| Senaryo | serena-rs | Serena 2.1.0 |
|---|---:|---:|
| Süreç + initialize + tools/list | 4 ms | 988 ms |
| Sıcak `get_symbols_overview` | 0,3 ms | 101 ms |
| Sıcak `find_symbol` (proje / tek dosya) | 1-1,4 ms / 0,2 ms | 106-109 ms / 102 ms |
| Sıcak `find_referencing_symbols` | 4 ms | 136 ms |
| `search_for_pattern` | 90 ms | 286 ms |
| Yeni oturumda daemon ile ilk referans | ~4 ms | — |

Soğuk ilk çağrı her iki tarafta da dil sunucusunun ilk yüklenmesini beklediği için ~4-5 saniyedir; kalıcı daemon ve disk hafızası sonraki oturumlarda bu maliyeti ortadan kaldırır.

## Araçlar (30)

- **Proje/oturum:** `activate_project`, `get_current_config`, `initial_instructions`, `onboarding`
- **Dosya ve arama:** `read_file`, `create_text_file`, `list_dir`, `find_file`, `search_for_pattern`, `replace_content`, `replace_in_files` (dry-run + `occurrence_ids` ile seçili uygulama)
- **Semboller:** `get_symbols_overview`, `find_symbol`, `find_referencing_symbols`, `find_implementations`, `find_type_hierarchy`, `find_declaration`, `get_diagnostics_for_file`
- **Sembol düzenleme:** `replace_symbol_body`, `insert_after_symbol`, `insert_before_symbol`, `rename_symbol`, `safe_delete_symbol`
- **Bellek:** `write_memory`, `read_memory`, `list_memories`, `delete_memory`, `rename_memory`, `edit_memory`
- **Kabuk:** `execute_shell_command`

## Bilinen sınırlar

- Java desteği yoktur.
- Desenler Rust `regex` sözdizimiyle derlenir: Python'daki lookaround (`(?=...)`, `(?<=...)`) ve desen içi geri referanslar desteklenmez. Regex modu DOTALL + MULTILINE çalışır; değiştirme metninde grup geri referansı için `$!1`, `$!2` kullanılır.
- Dil sunucusu `textDocument/declaration` desteklemiyorsa, bildirmiyorsa veya boş/null sonuç döndürürse tanım (`textDocument/definition`) isteğine düşülür; o da boşsa anlaşılır hata verilir.
- `find_implementations` için `textDocument/implementation` desteklenmiyorsa `typeHierarchy/subtypes` denenir; iki yöntem de desteklenmiyorsa net hata döner. Dil sunucusu `textDocument/prepareTypeHierarchy` desteklemiyorsa yalnızca `subtypes` yönü, `textDocument/implementation` sonuçlarıyla (ör. TypeScript) doldurulur; `supertypes` için sunucu hatası döner.
- Push tabanlı tanılamada (`publishDiagnostics`) bildirimlerin sürümü/seq'i takip edilir; hedef sürüme uygun bildirim gelene kadar en fazla 2 saniye beklenir, uygun bildirim gelmezse sonuç boş dönebilir.
- Bir dil sunucusu kurulu değilse ilgili dilin araçları anlaşılır bir kurulum hatası verir; `get_current_config` eksik sunucuyu `not installed` olarak gösterir.
- Dil sunucusu yeni başlatıldıysa veya hâlâ indeksleme yapıyorsa çapraz dosya referans ve yeniden adlandırma sonuçları ilk istekte eksik olabilir; bir süre sonra tekrar deneyin.
- Regex değiştirmede aşırı eşleşme (ambiguous) tespiti yapılmaz; eşleşme sayısı yalnızca `allow_multiple_occurrences` ile denetlenir.
- `line_ending` proje ayarı okunur ancak dosya yazımlarında satır sonu dönüşümü uygulanmaz.
- `language_servers` yapılandırılmış ama hiçbiri desteklenmiyorsa o diller için sembol araçları çalışmaz ve anlaşılır bir hata verir; `get_current_config` ham yapılandırmayı gösterir.

## Önbellek ve arka plan ısıtma

- Sembol sonuçları dosya değişikliği (mtime + boyut) denetimiyle kalıcı olarak diskte saklanır: `SERENA_RS_CACHE_DIR` varsa orada, yoksa `$XDG_CACHE_HOME/serena-rs` veya `~/.cache/serena-rs` altında. Böylece yeni oturumda değişmeyen dosyalar için dil sunucusuna tekrar sembol isteği gönderilmez.
- MCP `initialize` yanıtından sonra proje türüne uygun dil sunucusu (ör. `Cargo.toml` varsa rust-analyzer) arka planda başlatılır; ilk araç çağrısı beklemez. Sunucu hazır olunca 400 dosyaya kadar projelerde semboller de arka planda çekilip kalıcı hafızaya yazılır; böylece ilk `find_symbol` genellikle beklemeden döner. Kapatmak için `SERENA_RS_NO_WARMUP=1`.
- Ölen dil sunucusu bir sonraki istekte otomatik yeniden başlatılır; rust-analyzer'ın arka plan cargo check sırasında verdiği geçici "content modified"/"server cancelled" hataları sınırlı kez yeniden denenir.
- Rust'ta `impl Score` / `impl<T> Trait for Type` biçimli kapsayıcılar için `Score/metot` ve `Type/metot` ad yolları da kabul edilir (görünen ad değişmez).
- Rust dil sunucusu başlatılırken `experimental/serverStatus` (quiescent) sinyali en fazla 20 saniye beklenir; sinyal gelirse ilk referans/yeniden adlandırma sorguları eksik indeksle başlamaz.

## Kalıcı yerel daemon (oturumlar arası ortak sıcak sunucu)

- Aynı proje için ilk MCP oturumu arka planda proje başına tek bir yerel daemon başlatır; sonraki oturumlar (başka pencereler/ajanlar) doğrudan bu sıcak daemon'a bağlanır. Böylece yeni oturumda dil sunucusu, sembol hafızası ve açık doküman durumu yeniden yüklenmez; ilk referans/tanılama sorguları da milisaniyelerde döner.
- Soket `$XDG_RUNTIME_DIR/serena-rs/` (yoksa `/tmp/serena-rs-<uid>/`) altında yalnız oturum sahibinin erişebileceği izinlerle (dizin 0700, soket 0600) tutulur. Daemon son istemci ayrıldıktan sonra varsayılan 900 saniye boşta kalınca dil sunucusunu kapatıp çıkar (`SERENA_RS_DAEMON_IDLE_SECS` ile değiştirilebilir).
- Paylaşılan daemon'da `activate_project` birden çok oturumu etkilememesi için kapalıdır; proje değiştirmek için doğrudan hedef projeyle başlatın veya `SERENA_RS_NO_DAEMON=1` ayarlayın. Daemon'u tamamen kapatmak için de `SERENA_RS_NO_DAEMON=1` kullanılabilir; bu durumda eski her-süreç-kendi-sunucusu davranışı geçerlidir.
- Kalıcı daemon yalnız Unix/Linux/macOS'ta kullanılır; Windows'ta doğrudan yerel mod çalışır. Proje ayarları (`.serena/project.yml` vb.) veya ilgili ortam değişkenleri değişince yeni oturumlar otomatik olarak yeni daemon başlatır; eski daemon boşta kalınca kapanır.

## Test ve derleme

```bash
cargo test
cargo check
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo build --release
# TypeScript dil sunucusu varsa uçtan uca duman testi (yoksa atlar):
python3 scripts/smoke_test.py
# Rust dil sunucusu varsa uçtan uca duman testi (yoksa atlar):
python3 scripts/rust_smoke_test.py
# Kalıcı daemon testi (yalnız Unix/Linux, rust-analyzer gerekir):
python3 scripts/daemon_smoke_test.py
# Sunucular PATH'te değilse:
SERENA_RS_TYPESCRIPT_BIN=/tam/yol/typescript-language-server python3 scripts/smoke_test.py
SERENA_RS_RUST_BIN=/tam/yol/rust-analyzer python3 scripts/rust_smoke_test.py
```

Duman testleri geçici bir proje (TypeScript veya Rust workspace) üretir, `target/debug/serena-rs` (veya `SERENA_RS_BIN`) binary'sini MCP stdio ile başlatır ve `cargo test` süresini şişirmemek için ayrı çalışır.
