# Entscheidungen (Decision Log)

Jede Entscheidung mit Datum, Begründung und Konsequenz. Neue Einträge unten anhängen.

## D1 – Lizenz LGPL-2.1-or-later (2026-12-13)
Ein Rust-Port von `af_loudnorm.c` / `ebur128.c` (LGPL-2.1+) ist ein abgeleitetes Werk. FastLoud steht daher
unter LGPL-2.1-or-later (`LICENSE`). Direkte Portierung des FFmpeg-Codes ist erlaubt; Attribution in den
Quelldateien beibehalten. Jede neue Abhängigkeit muss LGPL-kompatibel sein.

## D2 – Fixierter FFmpeg-Stand: n9.0.2 (2026-12-13)
`third_party/FFmpeg` ist ein Git-Submodul auf Tag `n9.0.2`, Commit `946fcce07b6dcd0331c8cc609192aeff5e1924f8`.
Das entspricht exakt der installierten Homebrew-Version (libavcodec 63.1.102, libavfilter 12.1.102, …),
sodass Referenzausgaben des `ffmpeg`-Programms direkt vergleichbar sind. Stufe 1 linkt gegen die
Homebrew-Bibliotheken (per pkg-config, austauschbar über `PKG_CONFIG_PATH`); ein eigener minimaler
FFmpeg-Build folgt später.

## D3 – Definition „1:1 wie FFmpeg“ (Referenzpipeline) (2026-12-13)
Referenz ist das `ffmpeg`-CLI n9.0.2 mit **`-ar <Eingangsrate>`**:

```
ffmpeg -i IN -map 0 -c copy -c:a <codec> -b:a <bitrate> -ar <rate> -filter:a:N loudnorm=... OUT
```

Begründung: loudnorm arbeitet im dynamischen Modus intern mit 192 kHz. Ohne `-ar` wählt das CLI die
Encoder-Rate, die 192 kHz am nächsten liegt – bei AC3 48 kHz, bei **AAC aber 96 kHz**, bei PCM 192 kHz.
FastLoud behält standardmäßig die Eingangsrate (D5), das entspricht `-ar <Eingangsrate>`.

Filterkette (identisch zum CLI, siehe `docs/ffmpeg-cli-audio-path.md`):
`abuffer → [auto aresample] → loudnorm → [auto aresample] → aformat → abuffersink`.
Die Konverter fügt libavfilter mit Standardoptionen selbst ein. Wichtig für die spätere eigene Engine:
Das Upsampling 48→192 kHz rechnet swresample intern in **float (FLTP)**, das Downsampling in **double (DBLP)**.

## D4 – Two-Pass-Rezept (2026-12-13)
Wie das verbreitete FFmpeg-Rezept: Pass 1 `print_format=json`, Pass 2 mit
`measured_I/measured_LRA/measured_TP/measured_thresh/offset` = **exakt die von Pass 1 gedruckten Strings**
(`%.2f`-gerundet) und `linear=true`. Ist die Bedingung für den linearen Modus nicht erfüllt
(`measured_LRA > LRA` oder True Peak würde überschritten), fällt loudnorm still auf dynamisch zurück –
bei Spielfilmen (LRA 15–22 LU) mit `LRA=11` ist das der Normalfall. Nicht-endliche Messwerte
(digitale Stille, `-inf`) ⇒ Pass 2 läuft ohne Messwerte (Single-Pass-Verhalten), mit Warnung.
Standard ist `--passes 2`.

## D5 – Standard-Ausgabecodec = Quellcodec (2026-12-13)
Ohne `--codec`: gleicher Codec (Encoder per Codec-ID), gleiche Bitrate, gleiche Kanalbelegung,
gleiche Samplerate wie die Quelle. Entscheidung des Projektinhabers.

## D6 – Zeitstempel und Container (2026-12-13)
* Wie das CLI ohne `-copyts`: alle Zeitstempel um `-start_time` verschoben, Kapitel ebenso.
* Kopierte Streams: Codec-Parameter, Zeitbasis, Disposition, Metadaten, Codec-Tag-Regel wie `streamcopy_init`.
* Neu kodierte Audiostreams: Metadaten der Quelle **ohne** veraltete mkvmerge-Statistik-Tags
  (`BPS`, `DURATION`, `NUMBER_OF_FRAMES`, `NUMBER_OF_BYTES`, `_STATISTICS_*`) – das CLI kopiert diese
  ungeprüft, obwohl sie nach dem Neukodieren falsch sind. Tag `encoder` = `FastLoud <ver> (lavc <encoder>)`.
* Unbekannte/nicht muxbare Streams (z. B. Data) werden mit Warnung verworfen.
* Matroska-Dateien sind nie byte-identisch (zufällige UIDs, Datum) – verglichen werden Paketdaten,
  Zeitstempel, Parameter, Tags und Kapitel (`scripts/ffref.py`).

## D7 – Pipeline-Architektur Stufe 1 (2026-12-13)
Demux-Thread → je ausgewählter Audiospur ein Worker-Thread (Decode → loudnorm-Graph → Encode) →
Mux-Thread. Video/Untertitel/Anhänge gehen ohne Dekodierung direkt zum Muxer. Alle Queues begrenzt
(Worker 48 Pakete, Muxer 256) ⇒ Backpressure, konstanter Speicher. Der Muxer puffert nur, bis alle
Encoder initialisiert sind (Parameter stehen erst nach dem ersten dekodierten Frame fest, wie im CLI).
Mehrere Audiospuren werden bereits parallel verarbeitet.

Exakt vom CLI übernommen (`crates/fastloud/src/timing.rs`, `pipeline.rs`), nachdem die synthetische
Suite Abweichungen in Paketierung und Zeitstempeln gezeigt hatte:
* Decoder-Zeitstempel wie `audio_ts_process()` (ffmpeg_dec.c): stichprobengenaue, geglättete pts in `1/rate`.
* Encoder wird erst beim **ersten gefilterten Frame** geöffnet (`enc_open`, ffmpeg_enc.c): Format, Rate,
  Layout aus dem Frame; bei Encodern ohne variable Framegröße `frame_size = nb_samples` des ersten Frames
  (relevant z. B. für FLAC); `bits_per_raw_sample = min(Decoder, Bytes×8)`; Flags `FRAME_DURATION`,
  `GLOBAL_HEADER` (mkv), `thread_count = 0`.
* Frames werden wie in der Sync-Queue des CLI (sync_queue.c) auf `frame_size` zerlegt; jedes Frame trägt
  `duration` – sonst stimmt die Dauer des letzten AC3/E-AC3-Pakets nicht.

Bekannte Abweichungen vom CLI (bewusst, ohne Einfluss auf die Vergleichsfälle):
* Formatwechsel mitten im Stream ⇒ Fehler (CLI baut den Graphen neu auf und verliert dabei den loudnorm-Zustand).
* Downmix-Side-Data wird nicht an `abuffer` übergeben; relevant nur bei Kanal-Remix, den FastLoud nicht macht.

Bekannte, noch offene Abweichung (gefunden 2026-12-15, nicht untersucht):
* Endet eine Audiospur deutlich vor den übrigen Streams (Testdatei `work/clips/testmovie2-ashort.mkv`:
  Spur a:0 nach 60 s abgeschnitten, Video 126 s), schlägt in ffref (2 Pässe) die Prüfung
  `audio packet timestamps` fehl (pts/dts/Dauer der Audiopakete in Dateireihenfolge), und die
  FFmpeg-CLI schreibt für die gekürzte Spur kein Kanal-Layout (`channel_layout` leer statt
  `5.1(side)`). PCM, Statistik und Paketdaten aller Streams sind identisch. Tritt schon mit dem
  Stand vor A1b auf (`fd3e212`, `3c32a05`), ist also keine Folge von D15.

Fälle, in denen schon das CLI scheitert und FastLoud identisch scheitert (gewollt, 1:1):
* Eingang < 3 s mit FLAC: loudnorm gibt alles als ein Frame aus, FLAC lehnt die Blockgröße ab.
* Two-Pass mit gemessener Lautheit > 0 LUFS: `measured_I` liegt außerhalb [-99, 0].

## D8 – Validierungsprinzip (2026-12-13)
Ein Ergebnis gilt nur als korrekt, wenn `scripts/ffref.py` gegen das CLI „identical“ meldet
(Statistik-Strings, PCM-SHA-256, Paketdaten aller Streams, Audio-Zeitstempel, Tags, Kapitel).
Für bitgenaue Lokalisierung von Abweichungen: `fastloud pcm` + `pcmdiff`.

## D9 – Bitgenau heißt: wie der Referenz-Build gerechnet hat (2026-12-13)
Die Bits hängen nicht nur vom C-Quelltext ab: clang fasst `a*b+c` innerhalb eines Ausdrucks zu FMA
zusammen, die Fenstersummen, K-Filter, Gauß-Glättung und Limiter-Hüllkurven sind im Homebrew-Binary
fusioniert, die Histogrammsummen nicht (docs/loudnorm-algorithm.md §5). Homebrew baut FFmpeg über
seinen Compiler-Shim effektiv mit `-Os` (der Shim ersetzt alle `-O*`). Entscheidung:
* Referenz = FFmpeg n9.0.2 auf arm64/macOS wie von Homebrew gebaut (System-libm).
* `scripts/build-ffmpeg.sh` baut denselben Stand mit `-Os` und Symbolen nach `work/ffmpeg/n9.0.2`;
  geprüft bitidentisch zu Homebrew (loudnorm-PCM, reiner Decode, aresample 192 kHz; FastLoud gegen
  diese Bibliotheken: ffref identisch). Er dient für Profiling und als Teilstufen-Orakel.
* Andere Plattformen/Compiler bekommen einen eigenen Referenzsatz, bevor dort „bitidentisch“
  behauptet wird.

## D10 – Weg zur eigenen Engine (2026-12-13)
* Portieren statt einbinden: `ebur128.c`, `af_loudnorm.c` und die zwei benutzten swresample-Kernel
  werden aus dem fixierten FFmpeg (LGPL-2.1+) nach Rust portiert, mit Herkunftsangabe.
  sdroege/ebur128 (MIT) nur als Vergleich, nicht als Basis (Flush-to-Zero, gebackene Tabellen).
* Reihenfolge: Teilstufen-Orakel → treuer skalarer Port → Verifikation → erst dann optimieren
  (docs/optimization-plan.md). Kein Optimierungsschritt ohne erneuten Bitvergleich.
* Unabhängig davon und sofort: Encoder/Decoder je Stream in eigene Threads (bitneutral, M5).

## D11 – Native Kette und Backend-Wahl (2026-12-13)
* `--backend native` rechnet mit den Rust-Ports aus `fastloud::native`: ebur128, loudnorm
  (einschließlich der libavfilter-Semantik um den Filter: `ff_inlink_consume_samples`, EOF,
  pts/duration) und aresample/swresample für Float/Double-Formate. Jeder Port ist per
  Differenztest gegen den kompilierten C-Code bitweise abgesichert.
* Die Formataushandlung bleibt bei libavfilter: Für jeden Konvertierschritt wird der Graph
  `abuffer → aformat → abuffersink` konfiguriert und das ausgehandelte Format gelesen. Gerechnet
  wird nativ, wenn der Port die Kombination abdeckt, sonst über genau diesen Graph
  (Ganzzahlformate s16/s32, Layoutwechsel). Damit kann sich nur das *Wie*, nie das *Was* der
  Konvertierung unterscheiden.
* `auto` bleibt `reference`, bis `native` auf Clips, synthetischer Suite und ganzen Filmen
  „identical“ ist und vermessen wurde.
* **Nachtrag 2026-12-13:** Bitgleichheit ist erreicht (alle drei Filme identisch, M6). `native` ist
  aber noch nicht schneller (Kette ≈ 4–9 % langsamer, Upsampler ≈ 2,8×, M6). `auto` wählt das
  schnellste bitidentische Backend und bleibt darum `reference`, bis `native` messbar schneller ist.
* **Nachtrag 2026-12-14:** Nach Stufe 5 ist `native` identisch auf Ausschnitten, Suite und allen drei
  Filmen und 7,3× (Kette) bzw. 5,5–6,9× (e2e gegen FFmpeg) schneller (M7). Die CLI wählt mit `auto`
  (Standard) darum `native`; `reference` bleibt wählbar. Die Bibliothek (`Backend::default()`) bleibt
  `Reference`, bis eine eigene Auswahl-Logik (Stufe 9) dort entscheidet.
* `native-cref` (Cargo-Feature `cref`) ist nur Diagnose: Rust-loudnorm über FFmpegs kompiliertem
  ebur128, Konvertierung durch libavfilter. Damit lassen sich Integrations- von Portfehlern trennen.

## D12 – Pass 2 spielt die Eingangsmessung von Pass 1 ab (2026-12-14)
* Ist Pass 2 dynamisch, sieht loudnorms `r128_in` exakt dieselbe Eingabe wie in Pass 1 (gleicher
  Decoder, gleiche Aufwärtskonvertierung, gleiche Chunks, gleiche `r128_in`-Konfiguration). Pass 1
  zeichnet darum jede `InMeasure` und die vier Eingangsergebnisse von `uninit()` auf (`InTrace`,
  mit Schlüssel aus Kanalzahl, Layout, Rate, `dual_mono`, dynamischem Start); Pass 2 spielt sie ab
  (`InSource::Replay`): keine `InMeter`-Stufe, keine ebur128-Arbeit auf der Eingangsseite. Es
  wird nichts neu gerechnet, nur Werte übernommen, die Pass 1 mit derselben Operationsfolge
  berechnet hat.
* Absicherung: jeder dekodierte Frame wird vor der Kette gehasht (FNV-1a über u64-Wörter, 4 Bahnen;
  Sample-Anzahl, Format, Kanäle, Rate, Rohbytes). Pass 2 vergleicht Frame für Frame; Abweichung,
  andere Frame-Zahl, andere Chunk-Zahl/-Größe in loudnorm oder fehlende Chunks ergeben
  `Error::ReplayMismatch`, `normalize()` (und `pcm --two-pass` in eine Datei) loggt eine Warnung
  und wiederholt Pass 2 ohne Replay.
* Nicht abgespielt wird bei linearem Start von Pass 2, bei abweichendem Schlüssel, beim
  Referenz-Backend, in Einzel-Pass-Läufen und bei `pcm` nach stdout (ein Fallback könnte
  Geschriebenes nicht zurücknehmen). `FASTLOUD_REPLAY=0` schaltet es ab.
  `FASTLOUD_TEST_CORRUPT_REPLAY=1` (nur Test) erzwingt eine Abweichung beim 3. Frame.

## D13 – Mehrere Audiospuren nacheinander als Standard (2026-12-14)
* Entscheidung des Auftraggebers nach M9: Spur für Spur braucht ~22–27 % weniger CPU-Zeit bei
  12–22 % mehr Wandzeit. `--tracks sequential` ist Standard, `--tracks parallel` bleibt wählbar
  (`normalize` und `analyze`; Bibliothek: `CommonOptions::tracks`).
* Ablauf bei n > 1 gewählten Spuren: Pass 1 läuft je Spur einzeln (der Demuxer verwirft alle anderen
  Streams). Pass 2 kodiert die Spuren 1 … n−1 je in einen Paket-Spool (`spool.rs`) und lässt den
  Ausgabe-Container nur planen, nicht schreiben; der letzte Lauf kodiert Spur n und muxt die
  gespoolten Pakete im Gleichschritt mit dem Demuxer (Zeitstempelvergleich), dazu Video, Untertitel
  usw. wie bisher. Bei einer Spur ändert sich nichts (kein Spool).
* Der Spool speichert jedes Paket so, wie der Encoder es geliefert hat: Nutzdaten, pts/dts, Dauer,
  Flags, Zeitbasis und alle Seitendaten (z. B. FLAC-`NEW_EXTRADATA` mit STREAMINFO/MD5 im letzten
  Paket). Codec-Parameter und Zeitbasis bleiben im Speicher. Ablage neben der Ausgabedatei
  (`.<name>.fastloud-<pid>-<n>.spool`, gleiches Dateisystem), Löschen beim Verlassen in jedem Fall.
  Platzbedarf = kodierte Größe der Spuren 1 … n−1 (AC3 384 kbit/s: ~170 MB je Stunde und Spur).
* Ergebnis gleich dem parallelen Modus: Pakete, Reihenfolge im Container, Zeitstempel,
  Stream-Header; die Matroska-Datei unterscheidet sich nur in den zufälligen UIDs (die unterscheiden
  sich auch zwischen zwei parallelen Läufen).
* D12 je Spur: eine Abweichung beim Abspielen wiederholt nur den betroffenen Lauf.
* Nebenbei behoben: bei `--audio` mit absteigender Reihenfolge (z. B. `1,0`) gingen die Pakete im
  parallelen Pass 2 an den falschen Worker.

## D14 – Kein GPU-Teil im Standardpfad (Stufe 7) (2026-12-15)
* Machbarkeitstest nach A1b (Entscheidung 2026-12-14), gemessen in M11 (Feature `gpu-probe`,
  `native/resample/gpu_probe.rs`, Metal). Im strikten Pfad kommt nur der Aufwärts-Resampler
  48 → 192 kHz in Frage: FFmpeg rechnet ihn in float32, alles andere (K-Filter, Summen, loudnorm,
  Limiter, Abwärts-Resampler) in double, und Apple-GPUs haben kein FP64.
* Ergebnis Resampler: auf echtem Audio bitgleich; Metal setzt fp32-Subnormale auf 0, also nur mit
  Eingangsprüfung und Rückfall auf die CPU einsetzbar. Der Kern ist 12× schneller als ein NEON-Thread,
  aber ein Dispatch je Frame kostet 215–224 µs und ist damit langsamer als die CPU; schneller erst ab
  ~8 Frames (0,26 s Audio) je Dispatch, gut ab 64 (2 s). Das verlängert Pufferung und Latenz der
  Pipeline wie A1b.
* Gewicht: Der Resampler-Thread ist zu 82 % belegt, der kritische Pfad ist der loudnorm-Thread
  (99,6 %, M11). Eine GPU würde die Wandzeit darum nicht verkürzen; sie spart höchstens die CPU-Zeit
  des Aufwärts-Resamplers (je Spur in beiden Pässen, 0,50 s je 120 s; ~15 % der e2e-CPU-Zeit), abzüglich
  Kopien und Prüfung, und bindet Metal-Code nur für macOS.
* Peak-Suche (`detect_peak`, 31 % des loudnorm-Threads) ist ordnungsunabhängig, aber mit dem
  Limiter-Zustand verzahnt und je 100-ms-Frame aufgerufen; nicht auf der GPU gemessen. Zuerst der
  SIMD-Vorfilter auf der CPU (Plan #7, Klasse A ohne Rückfallpfad).
* Frage (b), nicht-strikter float32-Pfad: nicht gebaut. Er wiche von FFmpeg ab und gehört zu Klasse C
  (Plan §5); erst bei einem nicht-strikten Modus wieder.
* Entscheidung: kein GPU-Teil im Standard- und strikten Pfad. Die Probe bleibt als Feature `gpu-probe`
  (macOS, nicht im Standard-Build, ignorierter Test) zum Wiederholen. Wiedervorlage, wenn der
  Aufwärts-Resampler zum kritischen Pfad wird: dann zuerst die CPU-Variante (Plan #6, Kanäle auf zwei
  Threads, bitgleich ohne Prüfung) messen, danach GPU mit Stapeln ≥ 64 Frames und Subnormal-Prüfung.
  Stufe 7 ist damit abgeschlossen.

## D15 – Schubweise Stufen: Warteschlange nach Samples, Rückhalt im Muxer (2026-12-15)
* Mit A1b gibt der Eingangsmesser seine Frames schubweise frei (je Ringumlauf, ~3 s Audio). Hinter
  der Warteschlange von 4 Frames wartete er nach jedem Schub auf loudnorm, die Stufen liefen
  abwechselnd statt nebeneinander: A1b sparte 10–12 % CPU-Zeit, kostete aber 6–9 % Wandzeit (M11).
* Eine Stufe kann statt einer Frame- eine Sample-Grenze für ihre Ausgangswarteschlange verlangen
  (`Stage::out_budget`, `chain/pipe.rs`). Ein Frame passt immer in eine leere Warteschlange; ein
  wartender Sender wird frei, sobald der Empfänger weg ist. Der verzögerte Eingangsmesser nutzt
  720 000 Samples (ein Ringumlauf bei 192 kHz plus ein Viertel). Nur Ablaufsteuerung, keine Rechnung
  geändert.
* Folge: Das Live-Audio hinkte dem Demuxer nun bis ~13 s hinterher (vorher ~9 s). libavformat
  (`av_interleaved_write_frame`) wartet auf ein Paket jedes Streams nur, bis die gepufferten Pakete
  `max_interleave_delta` (10 s) überspannen, und schreibt dann das älteste trotzdem. Die Reihenfolge
  der Pakete im Container hing damit vom Timing ab (2 Ausschnitt-Prüfungen MISMATCH, Reihenfolge von
  Lauf zu Lauf verschieden; PCM und Paketdaten gleich).
* Darum hält der Mux-Thread kopierte und gespoolte Pakete zurück (`Holdback`, `pipeline.rs`), bis
  jede in diesem Lauf kodierte Spur ihren Zeitpunkt erreicht hat (dts, sonst pts, `av_compare_ts`)
  oder fertig ist. libavformat bekommt so jedes Mal die reine dts-Reihenfolge wie bei der FFmpeg-CLI,
  deren Audio deutlich weniger als 10 s hinterherhinkt. Geprüft: 4 Läufe mit gleicher
  Paketreihenfolge, gleich dem Stand vor A1b und der FFmpeg-CLI (Abnahme `b8c481d`).
* Kosten: Speicher für bis zu einen Ringumlauf 192-kHz-Frames je Spur und für die zurückgehaltenen
  Video-/Untertitelpakete der Verzögerung (M11).

## D16 – Aufwärts-Resampler nur in der Analyse auf zwei Threads (2026-12-15)
* #6 teilt die Kanäle der Aufwärtswandlung (48 → 192 kHz) auf zwei Resampler in zwei Threads auf.
  Bitgleich ohne Prüfung: Der Zustand eines Resamplers hängt nur von den Framegrößen ab, jeder Kanal
  wird für sich gerechnet (M13).
* Gewinn und Kosten (M13): Die Stufe wird 1,6–1,7× schneller, e2e aber nur 6 % bei 8–11 % mehr
  CPU-Zeit. Die Mehrkosten sinken nur mit dem Gewinn (gebündelte Aufträge); vermutlich mehr Arbeit
  auf den Effizienzkernen.
* Entscheidung des Auftraggebers: Aufteilung nur, wenn hinter loudnorm keine Abwärtswandlung folgt,
  also in der Analyse (Pass 1, `analyze`). In Pass 2 und im einstufigen Lauf begrenzen Encoder und
  Abwärts-Resampler, dort bliebe nur die CPU-Zeit. Ergebnis: −4–5 % Wandzeit für +5 % CPU-Zeit
  (gegen −6 % / +10 % in beiden Pässen). Maßstab wie D13: CPU-Zeit zählt mit.
* `FASTLOUD_UP_SPLIT=0` schaltet die Aufteilung ganz ab; seriell (`FASTLOUD_THREADS=0`) ist sie aus.
* Wiedervorlage: Abwärts-Resampler aufteilen erst, wenn der Encoder nicht mehr begrenzt; Pass 1 der
  nächsten Spur neben Pass 2 der vorigen (Encoder-gebunden) statt mehr Threads je Stufe.
