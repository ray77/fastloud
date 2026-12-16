# FastLoud – Entwicklung

Projektziel und Anforderungen: [`../Readme.md`](../Readme.md). Entscheidungen: [`decisions.md`](decisions.md).
Messwerte: [`measurements.md`](measurements.md). CLI-Referenzanalyse: [`ffmpeg-cli-audio-path.md`](ffmpeg-cli-audio-path.md).

## Stand

| Stufe (Readme §10) | Status |
|---|---|
| 1. Grundprogramm mit originalem Loudnorm | **fertig** – Referenz-Backend über libavfilter; bitidentisch zum CLI verifiziert (ganzer Film, 3 Ausschnitte, 39 synthetische Fälle) |
| 2. Referenztests und Benchmark-Tools | **fertig** – `scripts/ffref.py`, `scripts/synth.py`, `pcmdiff`, `fastloud benchmark`, `scripts/bench.py`, `scripts/profile.py`, `scripts/build-ffmpeg.sh` |
| 3. Flaschenhalsanalyse | **fertig** – Profil mit Symbolen (M5), Rechenmodell `docs/loudnorm-algorithm.md`, Recherche `docs/prior-art.md`, Plan `docs/optimization-plan.md` |
| 4. Eigene bitidentische Engine | **fertig** – `--backend native` (D11): Rust-Ports von ebur128, loudnorm (+ libavfilter-Framing) und aresample/swresample; 78 Differenztests gegen den C-Code; ffref identisch auf 3 Ausschnitten (dynamisch, linear, 1 Pass), allen 39 synthetischen Fällen und allen drei ganzen Filmen (M6) |
| 5. Optimierungen | **erster Durchgang fertig** – NEON-Resampler, ebur128 mit Kanal-Lanes und 3-s-Präfix-Cache, Thread-Pipeline mit `r128_out`-Worker; bitidentisch auf Ausschnitten, Suite und ganzen Filmen; Kette 7,3× schneller als `reference`, e2e 5,5–6,9× schneller als die FFmpeg-CLI (M7). `auto` = `native` (D11). Danach `r128_in` als eigene Stufe (A1) und Pass-2-Abspielen der Eingangsmessung (D12): Kette 9,8× schneller als `reference`, e2e 6,9–10,6× schneller als die FFmpeg-CLI (M8). Kopien und Pufferwechsel abgebaut (B1): Kette 10,7–11,5× schneller als `reference`, e2e 7,5–11,5× schneller als die FFmpeg-CLI (M9). Spur für Spur als Standard (D13, M10). Verzögerte, verschränkte Fensterabfragen (A1b), laufende 400-ms-Ketten, Warteschlange nach Samples und Rückhalt im Muxer (D15): Kette 15,8–16,0× schneller als `reference`, e2e 7,9–13,6× schneller als die FFmpeg-CLI bei 4,1–4,3× weniger CPU-Zeit (M11). Gain-Rampe, Peak-Vorfilter und Limiter-Klemme mit NEON (#7): loudnorm-Stufe 1,45–1,51× schneller, e2e −16–17 % CPU-Zeit (M12). Aufwärts-Resampler in der Analyse auf zwei Threads (#6, D16): e2e −4–5 % Wandzeit bei +5 % CPU-Zeit (M13) |
| 7. GPU | **geprüft** – Machbarkeitstest gemessen (M11): kein GPU-Teil im Standardpfad (D14); Probe als Feature `gpu-probe` (macOS) |
| 6., 8.–10. | offen – SIMD-Restarbeiten, Backend-Auswahl, Builds, Doku |

## Voraussetzungen

* Rust ≥ 1.90 (getestet 1.99.1)
* FFmpeg 9.0.x mit Shared Libraries und pkg-config (macOS: `brew install ffmpeg pkg-config`)
* libclang für bindgen (macOS: Command Line Tools)
* Python 3 für die Skripte (nur Standardbibliothek)

```bash
git clone --recurse-submodules https://github.com/ray77/fastloud.git
cargo build --release
```

Eigenes FFmpeg statt System-FFmpeg: `PKG_CONFIG_PATH=/pfad/zu/ffmpeg/lib/pkgconfig cargo build --release`.

## Aufbau

```
crates/fastloud-ffi   bindgen-Bindings an libavformat/-codec/-util/-filter/swresample
crates/fastloud       Bibliothek: Pipeline, Backends (chain.rs), Mux, Probe, Benchmark
  src/native/         eigene Engine: ebur128, loudnorm (+ libavfilter-Framing), resample (aresample/swresample)
crates/fastloud-cref  Teilstufen-Orakel: FFmpegs kompiliertes ebur128.o aus work/ffmpeg (nur Tests/Diagnose)
crates/fastloud-cli   Programm `fastloud`
tools/pcmdiff         bitweiser PCM-Vergleich (Streaming, SHA-256, Lokalisierung von Abweichungen)
scripts/ffref.py      Referenzvergleich FastLoud vs. ffmpeg-CLI
scripts/synth.py      synthetische Grenzfall-Suite (ruft ffref.py)
scripts/bench.py      Benchmark-Harness: Varianten vs. ffmpeg-CLI, Historie
scripts/profile.py    Sampling-Profil (macOS sample / Linux perf) nach Bibliothek/Funktion
third_party/FFmpeg    fixierter FFmpeg-Quellstand n9.0.2 (Submodul, nur Referenz)
work/                 Testergebnisse und erzeugte Medien (nicht versioniert)
Samples/              Original-Testfilme (nicht versioniert, niemals verändern)
```

## Benutzung

```bash
fastloud input.mkv output.mkv --lufs -16 --true-peak -1.5 --lra 11   # 2 Passes, Quellcodec
fastloud input.mkv output.mkv --codec aac --bitrate 384k --passes 1
fastloud analyze input.mkv --lufs -16 --json
fastloud probe input.mkv
fastloud devices
fastloud pcm input.mkv out.f64 --audio 0 --format f64le --sample-rate 48000 --two-pass   # Validierung
fastloud input.mkv output.mkv --backend native          # eigene Engine statt libavfilter-loudnorm
```

Backends (`--backend`, für `normalize`, `analyze`, `pcm`, `benchmark`): `reference` = FFmpegs loudnorm
über libavfilter, `native` = eigene bitidentische Engine (D11), `auto` (Standard) = `native`.
`FASTLOUD_THREADS=0` schaltet die Threads der nativen Kette ab (Ausgabe identisch, langsamer).
`FASTLOUD_REPLAY=0` schaltet das Abspielen der Eingangsmessung von Pass 1 in Pass 2 ab (D12; Ausgabe identisch, langsamer).
`FASTLOUD_DEFER=0` schaltet die verzögerten 3-s-Fensterabfragen im Eingangsmesser ab (A1b; Ausgabe identisch, langsamer).
Mehrere Audiospuren laufen standardmäßig nacheinander (`--tracks sequential`, D13: weniger CPU-Zeit,
Zwischenspeicher neben der Ausgabedatei); `--tracks parallel` verarbeitet alle gleichzeitig.
`native-cref` (nur mit `cargo build --features fastloud-cli/cref`) ist ein Diagnose-Backend: eigener
loudnorm über FFmpegs kompiliertem ebur128, Konvertierung durch libavfilter.
GPU-Machbarkeitstest (D14, nur macOS, nicht im Standard-Build):
`cargo test --release -p fastloud --features gpu-probe gpu_probe -- --ignored --nocapture`.

Standardwerte der Zielparameter = loudnorm-Standardwerte (`I=-24`, `LRA=7`, `TP=-2`).
`--json` liefert einen maschinenlesbaren Bericht (Statistiken je Pass und Spur, Laufzeiten, PCM-Hash).
`--hash-pcm` berechnet SHA-256 der normalisierten PCM-Daten, `--dump-pcm DIR` schreibt sie zusätzlich raus.

Noch nicht umgesetzt (Readme §6): `demux`, `mux`, GPU-Backends, nicht-strikter Modus.

## Validierung

```bash
python3 -I scripts/ffref.py work/clips/clip.mkv --lufs -16 --lra 11 --tp -1.5 --passes 2
```

Vergleicht Statistik (Pass 1 und 2), PCM-SHA-256, Paketdaten aller Ausgabestreams, Audio-Zeitstempel,
Tags/Dispositionen und Kapitel gegen das ffmpeg-CLI. Bericht unter `work/ref/<name>-<zeit>/report.json`.

Längere Prüfungen und Messungen laufen nie gegen `target/`, sondern gegen eine eingefrorene Kopie,
die garantiert zum Commit passt:

```bash
B=$(scripts/freeze-bin.sh)     # baut den sauberen HEAD, legt work/verify/fastloud-<rev> (+ .txt) an
python3 -I scripts/ffref.py work/clips/clip.mkv --passes 2 --fastloud "$B"
```

Synthetische Grenzfälle erzeugen und alle prüfen (Ergebnis in `work/synth/summary.json`):

```bash
python3 -I scripts/synth.py            # erzeugt work/synth/*.mkv und vergleicht alles
python3 -I scripts/synth.py --no-generate --only flac,short
```

Abweichungen lokalisieren:

```bash
fastloud pcm IN a.raw --format f64le --sample-rate 48000 ...
ffmpeg -i IN -map 0:a:0 -af loudnorm=... -ar 48000 -c:a pcm_f64le -f f64le b.raw
pcmdiff a.raw b.raw --format f64le --channels 6 --rate 48000 --show 10
```

Mit `--backend native` (bzw. `--fastloud BIN`) prüfen beide Skripte die eigene Engine.

Differenztests der Ports gegen den kompilierten C-Code (brauchen den Referenz-Build aus
`scripts/build-ffmpeg.sh`). Fehlt er, bricht der Build von `fastloud-cref` ab, damit kein Test
unbemerkt ohne Vergleich „besteht“; `FASTLOUD_NO_ORACLE=1` baut bewusst ohne Orakel (die
Differenztests überspringen sich dann). In Git-Worktrees beide Pfade setzen:

```bash
export FASTLOUD_FFMPEG_BUILD=$PWD/work/ffmpeg/build-n9.0.2 FASTLOUD_FFMPEG_PREFIX=$PWD/work/ffmpeg/n9.0.2
cargo test --release --workspace        # u. a. native::ebur128, native::loudnorm, native::resample
```

Kurze Testausschnitte ohne Neukodierung: `ffmpeg -ss 600 -t 120 -i Samples/X.mkv -map 0 -c copy work/clips/x-120s.mkv`.

## Benchmarks

`fastloud benchmark` misst die Stufen eines Audiostreams einzeln, auf Audio im Speicher
(`--seconds`, Standard 120 s), mit Aufwärmlauf und mehreren gemessenen Läufen:

| Stufe | misst |
|---|---|
| `decode` | Demux + Dekodierung |
| `up` | Konvertierung auf dbl/192 kHz (swresample, wie vor loudnorm) |
| `loudnorm` | loudnorm allein (dynamisch, 192 kHz) |
| `down` | Rückkonvertierung auf Format/Rate der Quelle |
| `chain` | die echte Kette `up + loudnorm + down`, = Arbeit pro Stream im Normalisierungs-Pass |
| `linear` | loudnorm im linearen Modus (nur wenn loudnorm ihn mit den Zielen wählen würde) |
| `e2e` | `fastloud IN OUT` komplett (alle Pässe, Encoder, Mux), ganze Datei; nur mit `--stages all` oder `e2e` |

```bash
fastloud benchmark work/clips/testmovie1-120s.mkv --lufs -16 --lra 11 --true-peak -1.5
fastloud benchmark IN --stages all --repeat 3 --json
```

Bericht: Median/Min/Max, Echtzeitfaktor, genutzte Kerne (CPU-Zeit/Wandzeit), Peak-RSS,
Load-Average beim Start. **Nur auf sonst ruhigem Rechner messen** (Load < ~1,5), sonst streuen
die Werte stark.

`scripts/bench.py` vergleicht Binaries (z. B. zwei Commits) untereinander und mit dem ffmpeg-CLI
(`--ffmpeg`, Zeitmessung per `wait4`), legt Rohdaten unter `work/bench/<zeit>/` ab und hängt jede
Messung an `work/bench/history.jsonl` an (Git-Revision, Binary-Hash, Host, Last):

```bash
python3 -I scripts/bench.py work/clips/*.mkv --ffmpeg --lufs -16 --lra 11 --tp -1.5
python3 -I scripts/bench.py IN --variant alt=work/alt/fastloud --variant neu=target/release/fastloud
python3 -I scripts/bench.py IN --variant ref=BIN@reference --variant nat=BIN@native   # Backends
python3 -I scripts/bench.py --history
```

## Profiling

```bash
python3 -I scripts/profile.py --duration 15 -- target/release/fastloud pcm IN /dev/null \
    --format f32le --sample-rate 48000 --lufs -16 --lra 11 --true-peak -1.5
```

Ergebnis unter `work/profile/<zeit>/`: Anteile je Bibliothek, Self- und Inklusivzeit je Funktion
(nur „beschäftigte“ Samples; wartende Threads werden getrennt gezählt). Statische
FFmpeg-Funktionen erscheinen nur mit einem FFmpeg-Build mit Symbolen.

