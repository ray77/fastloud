# Messergebnisse

Nur tatsächlich gemessene Werte. Hardware, falls nicht anders angegeben: Apple M1 (8 Kerne, 16 GB),
macOS, FFmpeg 9.0.2 (Homebrew), Release-Build. Zeiten sind Wanduhrzeit einzelner Läufe (keine Statistik
über Wiederholungen) – nur als Größenordnung zu lesen, bis der Benchmark-Harness existiert.

## M1 – Baseline FFmpeg-CLI (2026-12-13)
Quelle: `testmovie1.mkv`, deutsche AC3-5.1-Spur, erste 600 s.

| Lauf | Zeit | Faktor Echtzeit |
|---|---|---|
| nur Decodieren (`-f null`) | 0,82 s | ≈ 730× |
| loudnorm-Analyse (`I=-16:TP=-1.5:LRA=11`, `-f null`) | 56,0 s (user 54,0 s) | ≈ 10,7× |

⇒ loudnorm macht ≈ 98 % der Laufzeit aus und läuft praktisch auf einem Kern. Decodieren ist kein Engpass.

## M2 – Bitvergleich FastLoud Stufe 1 vs. FFmpeg-CLI (2026-12-13)
2-Minuten-Ausschnitte (Stream-Copy) der drei Samples, `scripts/ffref.py`.

| Clip | Spuren | Modus | Ergebnis |
|---|---|---|---|
| testmovie2 (ab 20:00) | 2× AC3 5.1, 3× ASS | 2-Pass, I=-16/LRA=11/TP=-1.5 (dynamisch) | identisch (11/11 Checks) |
| testmovie1 (ab 10:00) | 1× AC3 5.1, Kapitel | 2-Pass, dynamisch | identisch (8/8) |
| testmovie1 | | 2-Pass, I=-24/LRA=25/TP=-2 (**linear**) | identisch (8/8) |
| testmovie3 (ab 15:00) | 2× AC3 5.1, SRT + PGS, Kapitel | 2-Pass, dynamisch | identisch (11/11) |
| testmovie3 | | 1-Pass, dynamisch | identisch (9/9) |

Synthetische Suite (`scripts/synth.py`, 39 Fälle, 125 Läufe, je bis 20 s): Mono/Stereo/5.1/7.1,
22,05/44,1/48/96 kHz, AC3/E-AC3/AAC/FLAC/PCM s16/s24/Opus, MKV und MP4, Stille, 0,5/2,9/3,0/3,1 s,
−60 LUFS, übersteuert (TP +4,3 dBTP), linearer Modus, Mehrspur mit Video/SRT/Kapiteln; je 1- und 2-Pass
mit loudnorm-Standardzielen und I=-16/LRA=11/TP=-1.5:
**119 identisch, 6 erwartete Fehler (CLI scheitert identisch), 0 Abweichungen** (2026-12-13, nach den
Korrekturen in D7; der erste Lauf zeigte 69 Abweichungen in Paketierung/Zeitstempeln, PCM und Statistik
waren schon damals überall identisch).

Zusätzlich `fastloud pcm` gegen `ffmpeg ... -c:a pcm_f64le/pcm_f32le -ar 48000`: SHA-256 identisch.

Laufzeiten aus denselben Läufen (2 min Audio, gleiche Maschine):

| Clip | FastLoud Pass 1 / Pass 2 | FFmpeg Pass 1 | FFmpeg Pass 2 (+ PCM-Hash-Ausgabe) |
|---|---|---|---|
| testmovie1 dynamisch | 11,0 / 16,4 s | 10,8 s | 18,9 s |
| testmovie2 (2 Spuren parallel) | 12,6 / 15,6 s | 13,4 s | 23,8 s |
| testmovie1 linear | 10,7 / 2,2 s | 11,6 s | 1,3 s |

Erwartungsgemäß ist Stufe 1 so schnell wie FFmpeg (gleicher Filtercode). Auffällig und für Stufe 3
vorgemerkt: der **lineare Pass ist bei FastLoud langsamer** (2,2 s vs. 1,3 s, inkl. `--hash-pcm`).

## M3 – Ganzer Film: testmovie1 (2026-12-13)
`testmovie1.mkv`, 2:08:44 (7724,7 s), HEVC + 1× AC3 5.1 384 kbit/s, 36 Kapitel;
`scripts/ffref.py --lufs -16 --lra 11 --tp -1.5 --passes 2`.

Ergebnis: Pass-1- und Pass-2-Statistik, **PCM-SHA-256 des ganzen Films**, Paketdaten aller Streams,
Audio-Zeitstempel, Dispositionen/Tags und alle 36 Kapitel **identisch**. Einzige Abweichung im ersten
Lauf: globales `creation_time`-Tag (das CLI entfernt `creation_time`, `company_name`, `product_name`,
`product_version`); korrigiert und an einem Ausschnitt mit diesen Tags verifiziert.

| Lauf | Zeit | Faktor Echtzeit |
|---|---|---|
| FastLoud Pass 1 (Analyse) | 703,4 s | 11,0× |
| FastLoud Pass 2 (Normalisierung + Mux) | 891,5 s | 8,7× |
| FastLoud gesamt | 1594,9 s (26,6 min) | 4,8× |
| ffmpeg Pass 1 | 687,2 s | 11,2× |
| ffmpeg Pass 2 (+ zweite loudnorm-Instanz für den PCM-Hash, parallel) | 961,6 s | 8,0× |

Einschränkung: während FastLoud Pass 1 lief rund 10 min parallel die synthetische Suite. Die Zahlen
bestätigen nur die Größenordnung (Stufe 1 ≈ FFmpeg); belastbare Benchmarks folgen mit dem Harness.

## M4 – Erstes Profil des dynamischen Modus (2026-12-13)
`/usr/bin/sample` (6 s, 1 ms Intervall) auf `fastloud pcm` (testmovie1-120s, I=-16/LRA=11/TP=-1.5),
Homebrew-Bibliotheken ohne Symbole, Zuordnung per Bibliothek und Disassembly. Parallel lief ein
weiterer Prozess (Vollfilm-Validierung) – Anteile, keine absoluten Zeiten.

| Bereich | Anteil an CPU-Samples |
|---|---|
| libavfilter (loudnorm + ebur128) | 80,0 % |
| libswresample (48→192 kHz float, 192→48 kHz double) | 18,8 % |
| libavcodec (AC3-Decode) | ≈ 0 % |

Heißeste Schleife in libavfilter (Disassembly `ldr d3; fmadd d2,d3,d3,d2` mit Stride = Kanalzahl) ist
`ebur128_calc_gating_block` (ebur128.c:391–431): sequentielle Quadratsumme je Kanal über das Fenster.
loudnorm ruft im dynamischen Modus pro 100-ms-Frame `ff_ebur128_loudness_shortterm` für den Eingang
auf (af_loudnorm.c:546), für den Ausgang nur solange `above_threshold == 0` (af_loudnorm.c:549–558;
Korrektur 2026-12-13, siehe docs/loudnorm-algorithm.md) – jedes Mal 3 s × 192 000 × Kanäle
Multiply-Adds neu, mit einer einzigen seriellen Abhängigkeitskette (latenzgebunden).

Folgerungen für Stufe 3/4 (noch zu verifizieren):
* Bitgenau beschleunigbar: Kanäle sind unabhängige Akkumulatoren ⇒ SIMD über Kanäle, Reihenfolge je Kanal unverändert.
* Die Eingangs-Fenstersummen hängen nur vom (bekannten) Eingangssignal ab ⇒ können vorab und parallel
  über Threads berechnet werden; nur die Ausgangsseite ist an die sequentielle Gain-Kette gebunden.
* Laufende Summen (Prefix-Sums) wären schneller, ändern aber die Rundung ⇒ nur als nicht-strikte Option.

## M5 – Baseline-Benchmarks und Profil mit Symbolen (2026-12-13)
Werkzeuge: `fastloud benchmark`, `scripts/bench.py` (Rohdaten `work/bench/20261213-183023-baseline-engine`,
`…-184311-baseline-e2e`, `…-185624-baseline-linear`), `scripts/profile.py` mit eigenem FFmpeg-Build
(`scripts/build-ffmpeg.sh`, `-Os` wie Homebrew, mit Symbolen; bitidentisch zu Homebrew, siehe D9).
Apple M1 (4 Performance- + 4 Effizienzkerne), je 1 Aufwärm- + 3 Messläufe, Median.
**Einschränkung:** Andere Programme des Nutzers liefen (Load 1,6–5,9, ~60 % CPU frei); Streuung meist
< 5 %, einzelne Ausreißer bis 42 %. Größenordnungen belastbar, Einzelprozente nicht.

### Stufen (120 s Audio im Speicher, AC3 5.1 48 kHz, I=-16/LRA=11/TP=-1.5)
| Stufe | testmovie1 | testmovie2 | testmovie3 | Anteil an `chain` |
|---|---|---|---|---|
| decode (AC3) | 0,13 s | 0,17 s | 0,19 s | – |
| up (fltp 48k → dbl 192k) | 0,74 s | 0,75 s | 0,76 s | 6 % |
| loudnorm (dynamisch, 192k) | 9,17 s | 9,54 s | 9,81 s | 77 % |
| down (dbl 192k → fltp 48k) | 1,85 s | 2,34 s* | 1,89 s | 16 % |
| chain (= up + loudnorm + down) | 12,08 s | 12,46 s | 12,21 s | 100 % (≈ 10× Echtzeit) |
| ffmpeg-CLI decode + chain | 12,65 s | 12,59 s | 12,20 s | FastLoud ±3 % |

\* Ausreißer (Streuung 42 %). Eigener FFmpeg-Build gegenüber Homebrew: ±1–9 %, innerhalb des Rauschens.
Linearer Modus (testmovie1, I=-24/LRA=25/TP=-2): Stufe `linear` 1,14 s (≈ 105× Echtzeit).

### Ende zu Ende (`fastloud IN OUT`, 2 Pässe, Quellcodec AC3)
| Clip | FastLoud (Pass 1 + 2) | ffmpeg-CLI (Pass 1 + 2) |
|---|---|---|
| testmovie1 (1 Audiospur), dynamisch | 25,6 s (10,7 + 14,9) | 25,2 s (11,0 + 14,1) |
| testmovie2 (2 Audiospuren) | 26,6 s (12,0 + 14,6) | 26,7 s |
| testmovie3 (2 Audiospuren) | 27,3 s (12,4 + 14,9) | 27,7 s |
| testmovie1, linear (I=-24/LRA=25/TP=-2) | 12,7 s (10,7 + **1,94**) | 12,1 s (10,8 + **1,25**) |

* Pass 2 (dynamisch) ist teurer als Pass 1: mit `measured_thresh` bleibt die 3-s-Kurzzeitmessung des
  Ausgangs länger aktiv (`above_threshold == 0`), Profil unten: 44 % statt 37 %.
* **Linearer Pass 2 1,94 s vs. 1,25 s:** die Filterarbeit ist gleich schnell (ffmpeg `-f null` 1,23 s,
  FastLoud decode + linear 1,23 s). Das ffmpeg-CLI encodiert in einem eigenen Thread (AC3-Encode
  ≈ 0,6 s / 120 s vollständig überlappt); FastLoud dekodiert, filtert und encodiert pro Stream
  nacheinander in einem Thread. ⇒ Encoder in eigenen Thread (bitneutral).
* Mehrere Audiospuren laufen bereits parallel (2 Kerne bei testmovie2/testmovie3).

### Profil mit Symbolen (Anteil an beschäftigten Samples)
| Funktion | Pass-1-artig (chain) | Pass 2 dynamisch | Pass 2 linear |
|---|---|---|---|
| `ebur128_calc_gating_block` (Fenster-Quadratsummen, gesamt) | 55,0 % | 59,4 % | 48,8 % |
| – davon 3-s-Kurzzeit (`ff_ebur128_loudness_shortterm`, inkl.) | 36,7 % | 43,7 % | ~0 |
| – davon 400-ms-Blöcke und 3-s-LRA-Fenster (in `add_frames`) | ~18 % | ~16 % | ~49 % |
| `ebur128_filter_double` (K-Filter, Ein- und Ausgang) | 16,4 % | 14,0 % | 45,5 % |
| `resample_common_double` (192k → 48k, C) | 15,1 % | 13,6 % | – |
| Hochrechnen 48k → 192k (NEON) | 5,7 % | 4,1 % | – |
| Limiter (`true_peak_limiter`, `detect_peak`) | 3,5 % | 2,6 % | – |
| Formatkonvertierungen, `filter_frame`, Rest | ~4 % | ~4 % | ~5 % |

Bestätigt die Modellrechnung in docs/loudnorm-algorithm.md §4.2: die seriellen FMA-Ketten der
Fenstersummen sind der Engpass, danach K-Filter und Rückkonvertierung. Im linearen Modus ist die
gesamte loudnorm-Arbeit reine Statistik (Audio = Eingang × Konstante).

## M6 – Stufe 4: `native` gegen `reference` und FFmpeg (2026-12-13)
Binary: eingefroren aus Commit 50e7e88 (`work/verify/fastloud-50e7e88`), beide Backends aus demselben
Binary. Rohdaten `work/bench/20261213-203124-stage4-native`, Logs `work/verify/`.

### Bitvergleich (ffref, `--backend native`)
| Prüfung | Ergebnis |
|---|---|
| 3 Ausschnitte, 2 Pässe dynamisch (I=-16/LRA=11/TP=-1.5) | identisch |
| testmovie1 linear (I=-24/LRA=25/TP=-2), testmovie2 1 Pass (I=-14/LRA=5/TP=-1) | identisch |
| synthetische Suite (`synth.py`) | 119 identisch, 6 erwartete Abweichungen (XFAIL), 0 Fehler |
| **ganze Filme**: testmovie1 (1 Audiospur), testmovie2 und testmovie3 (je 2 Audiospuren) | **identisch** – Pass-1- und Pass-2-Statistik und PCM-SHA-256 jeder Audiospur, Paketdaten aller Ausgabestreams, Audio-Zeitstempel, Dispositionen/Tags/Codecs, Kapitel, globale Tags |

Gegenprobe `--backend reference` mit demselben Binary: Ausschnitte und Suite ebenfalls identisch.
Die Filmlaufzeiten (drei Filme und FFmpeg parallel) sind **keine** Geschwindigkeitsmessung.

### Geschwindigkeit (120 s Audio, Stufen im Speicher; je 1 Aufwärm- + 3 Messläufe)
**Einschränkung:** Messung unter Last – macOS `mediaanalysisd` belegte ~2 Kerne, Load 3,4 beim Start
und bis 19 am Ende (das Skript hatte 30 min vergeblich auf Load < 1,5 gewartet). Angegeben ist darum
das **Minimum** der drei Läufe; Mediane streuen bis 40 %. Belastbar sind nur die über alle Clips und
Läufe gleichgerichteten Unterschiede.

| Stufe (Minimum, s) | testmovie1 ref / native | testmovie2 ref / native | testmovie3 ref / native | Tendenz native |
|---|---|---|---|---|
| up (fltp 48k → dbl 192k) | 0,754 / 2,077 | 0,740 / 2,153 | 0,757 / 2,075 | **≈ 2,8× langsamer** |
| loudnorm (dynamisch, 192k) | 9,726 / 8,904 | 9,346 / 9,321 | 9,614 / 8,663 | gleichauf bis ~10 % schneller |
| down (dbl 192k → fltp 48k) | 2,152 / 2,105 | 1,862 / 2,112 | 1,857 / 2,123 | ≈ 13 % langsamer |
| chain | 12,448 / 12,929 | 12,023 / 13,063 | 12,303 / 13,307 | ≈ 4–9 % langsamer |
| e2e (2 Pässe, AC3) | 25,641 / 26,745 | 26,938 / 32,478 | 26,533 / 27,869 | im Rauschen, eher langsamer |

ffmpeg-CLI decode + chain (Median): 11,99 / 12,50 / 12,94 s – wie in M5 auf Höhe von `reference`.

* `up`: Der native Upsampler bildet die Rechenreihenfolge des NEON-Kernels von libswresample
  (4 Spuren, je zwei `fmla`, `(a0+a1)+(a2+a3)`) skalar nach; libswresample nutzt echte
  NEON-Assembly. Mit `std::arch`-Intrinsics in derselben Reihenfolge ist das bitneutral behebbar.
* `loudnorm`: Der reine Port ist ohne Optimierung bereits gleich schnell wie der C-Code.
* Fazit: Stufe 4 liefert Bitgleichheit, noch keine Beschleunigung (wie geplant: erst treu portieren,
  dann optimieren). `auto` bleibt deshalb `reference` (D11).

## M7 – Stufe 5: optimierte `native`-Engine (2026-12-14)
Binary: `work/verify/fastloud-1e244b2` (Commit 1e244b2, SHA-1 d79b170c…), alle Varianten aus
demselben Binary; `serial` = dasselbe Binary mit `FASTLOUD_THREADS=0` (keine Pipeline-Threads, kein
`r128_out`-Worker). Rohdaten `work/bench/20261214-115757-stage5`, Logs `work/verify/*-1e244b2*`.
Enthalten (D11, `docs/loudnorm-algorithm.md` §6): NEON-Resampler (A6/A7), ebur128 mit Kanal-Lanes
und 3-s-Präfix-Cache (A2/A3), Kette als Thread-Pipeline mit `r128_out` auf eigenem Worker (A4a).

**Korrektur:** Ein erster Lauf (`work/bench/20261214-101211-stage5`, Logs `*-fbaacc7*`) lief
versehentlich mit dem Build von fbaacc7 (ohne Threads); er ist nur für fbaacc7 gültig und deckt sich
mit der Spalte `serial` unten. Seitdem friert `scripts/freeze-bin.sh` Binaries nur noch direkt nach
einem Build des sauberen HEAD ein.

### Bitvergleich (ffref gegen FFmpeg 9.0.2)
| Prüfung | Ergebnis |
|---|---|
| 3 Ausschnitte, 2 Pässe dynamisch (I=-16/LRA=11/TP=-1.5), `native` | identisch |
| testmovie1 linear (I=-24/LRA=25/TP=-2), testmovie2 1 Pass (I=-14/LRA=5/TP=-1), `native` | identisch |
| testmovie3 2 Pässe mit `FASTLOUD_THREADS=0` | identisch |
| synthetische Suite, `native` | 119 identisch, 6 XFAIL (bewusste Ablehnungen), 0 Fehler |
| **ganze Filme** (testmovie1, testmovie2, testmovie3), `native` | **identisch** (alle Prüfpunkte wie M6) |
| Commit eb2a270 (`auto` = `native`), Suite und 5 Ausschnitt-Prüfungen ohne `--backend` | identisch (Suite 119 / 6 XFAIL / 0 Fehler) |

### Geschwindigkeit (120 s Audio; 1 Aufwärm- + 3 Messläufe, Median)
Load beim Start 1,47 (Ziel ≤ 1,5), am Ende 3,24; Streuung der drei Läufe meist < 1 %.

| Stufe (Median, s) | reference | native | serial | Faktor native/ref |
|---|---|---|---|---|
| up (fltp 48k → dbl 192k) | 0,74 | 0,58 | 0,58 | 1,28× |
| loudnorm (dynamisch, 192k) | 9,19–9,36 | 1,50–1,53 | 1,74–1,76 | 6,1× |
| down (dbl 192k → fltp 48k) | 1,85–1,86 | 0,54 | 0,54 | 3,4× |
| chain | 11,81–11,89 | 1,60–1,62 | 2,87–2,89 | **7,3–7,4×** |

Gegen die FFmpeg-CLI (gleiches Rezept wie ffref; Wand- und CPU-Zeit, Median):

| Ausschnitt | ffmpeg decode+chain | native decode+chain | ffmpeg e2e (2 Pässe) | native e2e | serial e2e | CPU-s e2e ffmpeg / native / serial |
|---|---|---|---|---|---|---|
| testmovie1 (1 Spur 5.1) | 11,94 | 1,75 (**6,8×**) | 24,57 | 3,57 (**6,9×**) | 5,90 (4,2×) | 25,8 / 7,8 / 6,8 |
| testmovie2 (2 Spuren) | 11,92 | 1,77 (**6,7×**) | 26,02 | 4,70 (**5,5×**) | 6,61 (3,9×) | 55,0 / 22,9 / 15,1 |
| testmovie3 (2 Spuren) | 11,92 | 1,78 (**6,7×**) | 26,50 | 4,74 (**5,6×**) | 6,66 (4,0×) | 54,8 / 22,7 / 15,4 |

* `reference` liegt wie in M5/M6 auf Höhe der FFmpeg-CLI (e2e 24,4 / 25,6 / 25,7 s).
* Ohne Threads ist `native` 4,1× (Kette) bzw. 3,9–4,2× (e2e) schneller; die Threads bringen weitere
  1,8× in der Kette bei ~2 Kernen. Der kritische Pfad ist jetzt der loudnorm-Thread
  (1,5 s ≈ Kettenzeit 1,6 s): `r128_in`, Limiter und das 3-s-Fenster bestimmen die Laufzeit.
* Das Ziel aus Readme §1 (5–10× gegenüber FFmpeg) ist auf diesem Rechner (M1) und diesen Ausschnitten
  erreicht: e2e 5,5–6,9×, bei 2,4–3,3× weniger CPU-Zeit als FFmpeg.
* Offen: Mit Threads steigt die CPU-Zeit bei zwei Spuren deutlich (22,9 statt 15,1 CPU-s, bei einer
  Spur 7,8 statt 6,8). Vermutlich laufen dann Stufen auf den Effizienzkernen (~10 Threads auf 4P+4E);
  per Profil prüfen, bevor weitere Threads dazukommen.

## M8 – Stufe 5: `r128_in` als eigene Stufe (A1) und Pass-2-Abspielen (D12) (2026-12-14)
Binaries: `m7` = `work/verify/fastloud-eb2a270` (Stand M7), `a1` = `fastloud-ed3ba0c` (SHA-1 8775b631…,
`r128_in` eine Pipeline-Stufe vor loudnorm), `d12` = `fastloud-b1828e1` (SHA-1 dc27f321…, zusätzlich D12:
Pass 2 spielt die Eingangsmessung von Pass 1 ab), `d12off` = dasselbe mit `FASTLOUD_REPLAY=0`, `ref` =
`fastloud-b1828e1 --backend reference`. Rohdaten `work/bench/20261214-164612-m8`, Logs
`work/verify/{accept,film,bench}-{ed3ba0c,b1828e1}*`, Profil `work/profile/20261214-171001-m8-tm2-threads`.

### Bitvergleich (ffref gegen FFmpeg 9.0.2)
| Prüfung | ed3ba0c (A1) | b1828e1 (A1 + D12) |
|---|---|---|
| synthetische Suite | 119 identisch, 6 XFAIL, 0 Fehler | 119 identisch, 6 XFAIL, 0 Fehler |
| 6 Ausschnitt-Prüfungen wie M7 (inkl. `FASTLOUD_THREADS=0`) | identisch | identisch |
| testmovie2 2 Pässe mit `FASTLOUD_REPLAY=0` | – | identisch |
| testmovie1 2 Pässe mit `FASTLOUD_TEST_CORRUPT_REPLAY=1` (erzwungener Hash-Fehler in Frame 3) | – | identisch; Warnung, Pass 2 läuft ohne Abspielen neu |
| **ganze Filme** (testmovie1, testmovie2, testmovie3) | **identisch** | **identisch** (Pass 2 mit Abspielen) |

Die SHA-1 der Binaries war vor und nach jeder Abnahme gleich.

### Geschwindigkeit (120 s Audio; 1 Aufwärm- + 3 Messläufe, Median)
Load beim Start 1,48, am Ende 3,36; Spannweite der drei Läufe meist < 1 %, e2e bis 2 %.

| Stufe (Median, s) | ref | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| up | 0,74 | 0,58 | 0,58–0,59 | 0,58–0,60 | 0,57–0,59 |
| loudnorm (dynamisch, 192k) | 9,20–9,25 | 1,50–1,52 | 1,08–1,09 | 1,07–1,08 | 1,08 |
| down | 1,86 | 0,54 | 0,54–0,56 | 0,55–0,56 | 0,55–0,56 |
| chain | 11,81–11,88 | 1,60–1,62 | 1,20–1,21 | 1,20–1,22 | 1,20–1,21 |
| Faktor chain gegen ref | 1 | 7,3–7,4× | **9,8–9,9×** | 9,7–9,9× | 9,8–9,9× |

Die Stufen `chain`/`loudnorm` laufen einen Pass ohne Pass-1-Spur, D12 wirkt dort nicht (d12 ≈ a1).

e2e (`fastloud IN OUT`, 2 Pässe, alle Spuren) gegen die FFmpeg-CLI, Wandzeit in s und Faktor gegen FFmpeg:

| Ausschnitt | ffmpeg | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| testmovie1 (1 Spur 5.1) | 24,48 | 3,55 (6,9×) | 2,62 (9,3×) | **2,31 (10,6×)** | 2,68 (9,1×) |
| testmovie2 (2 Spuren) | 26,16 | 4,63 (5,7×) | 4,60 (5,7×) | **3,78 (6,9×)** | 4,70 (5,6×) |
| testmovie3 (2 Spuren) | 26,01 | 4,78 (5,4×) | 4,69 (5,5×) | **3,78 (6,9×)** | 4,76 (5,5×) |

CPU-Sekunden e2e (Median):

| Ausschnitt | ffmpeg | m7 | a1 | d12 | d12off |
|---|---|---|---|---|---|
| testmovie1 | 25,6 | 7,7 | 9,1 | 7,8 | 9,3 |
| testmovie2 | 55,3 | 22,4 | 29,5 | 23,3 | 29,4 |
| testmovie3 | 54,9 | 22,7 | 29,8 | 23,6 | 29,8 |

* A1 verkürzt die Kette um 25 % (1,60 → 1,20 s) und e2e mit einer Spur um 26 %, kostet aber
  ~0,7 CPU-s je Kettenlauf mehr (eigener Thread, Übergaben). Mit zwei Spuren bringt A1 e2e fast nichts
  (4,63 → 4,60 s) bei +7 CPU-s: Zwei Spuren × zwei Pässe belegen dann ~6 Kerne auf 4P+4E; der Lauf ist
  durch die CPU begrenzt, nicht mehr durch einen einzelnen Thread.
* D12 spart in Pass 2 `r128_in` ganz ein: e2e −12 % (1 Spur) bzw. −18–19 % (2 Spuren), CPU-Zeit wieder
  auf Höhe von M7. Mit `FASTLOUD_REPLAY=0` entspricht `d12off` dem Stand `a1`.
* Ergebnis gegen die FFmpeg-CLI: e2e **6,9–10,6×** schneller bei 2,3–3,3× weniger CPU-Zeit.

### Profil (ganzer Film testmovie2, Pass 1, `b1828e1`, 20 s ab Sekunde 5)
Je Spur ein Thread pro Stufe; Belegung und Eigenzeit-Anteile (`sample`, nach Threads getrennt):

| Thread (je Spur) | belegt | größte Anteile |
|---|---|---|
| InMeter (`r128_in`) | 94–97 % | Fenstersummen (`acc_sq`, 3-s-Fenster alle 100 ms) 73–75 %, `memmove` 10 %, K-Filter 7–9 %, `madvise` 3 % |
| loudnorm (+ `r128_out`-Übergabe) | 67–72 % | `filter_frame` (Gain) 31–33 %, `memmove` 30–32 %, `detect_peak` 18 %, Limiter 9–10 %, `madvise` 7–8 % |
| up / down (je ein Thread) | 56–60 % | Resampler-Kern 55 %, `swr_convert` 21 %, `memmove` 14–15 % |
| `r128_out`-Worker | 38–41 % | Quadratsummen 57–60 %, K-Filter 29–34 % |
| Decoder/Demux | 9–28 % | libavcodec, `content_hash` (Pass-1-Spur für D12) 9–10 % |

* Kritischer Pfad ist jetzt der InMeter-Thread; fast seine ganze Zeit sind die seriellen Ketten der
  3-s-Fenster. Jede Fensterabfrage ist eine eigene, unabhängige Kette → auf mehrere Threads verteilbar
  (A1b), ohne die Summenreihenfolge zu ändern.
* Kopien (`memmove`) und Freigaben großer Puffer (`madvise`) kosten zusammen ~17 % der gesamten
  CPU-Zeit, im loudnorm-Thread 38 %. Sie ändern keine Rechnung und sind der nächste Hebel für die
  CPU-Zeit (zwei Spuren sind CPU-begrenzt).

## M9 – Stufe 5: Kopien und Pufferwechsel abgebaut (B1) (2026-12-14)
Binaries: `d12` = `work/verify/fastloud-b1828e1` (Stand M8), `b1` = `fastloud-7234c34` (SHA-1 1bd14ed9…),
`ref` = `fastloud-7234c34 --backend reference`. B1: Der Framer reiht Frame-Referenzen statt Kopien ein und
liest einen Chunk, der genau ein Frame ist, an Ort und Stelle; loudnorm schreibt direkt in Ausgabeframes aus
einem `AVBufferPool`; der `r128_out`-Worker bekommt eine Frame-Referenz; der Resampler verwendet seine
Ausgabepuffer wieder, gepackte Frames kommen aus dem Pool. Keine Rechnung geändert. Rohdaten
`work/bench/20261214-190319-m9`, Logs `work/verify/{accept,film,bench}-7234c34*`, Profil
`work/profile/20261214-192635-m9-tm2-threads`.

### Bitvergleich (ffref gegen FFmpeg 9.0.2, `7234c34`)
| Prüfung | Ergebnis |
|---|---|
| synthetische Suite | 119 identisch, 6 XFAIL, 0 Fehler |
| 8 Ausschnitt-Prüfungen wie M8 (inkl. `FASTLOUD_THREADS=0`, `FASTLOUD_REPLAY=0`, erzwungener Hash-Fehler) | identisch |
| **ganze Filme** (testmovie1, testmovie2, testmovie3) | **identisch** |

Die SHA-1 des Binaries war vor und nach der Abnahme gleich. Unit-Tests: 106 bestanden (neu: Puffer-Pool).

### Geschwindigkeit (120 s Audio; 1 Aufwärm- + 3 Messläufe, Median)
Load beim Start 1,46, am Ende 6,43. `d12` lief in M9 7–10 % langsamer als in M8 (gleiches Binary); die
Werte sind daher nur innerhalb von M9 vergleichbar.

| Stufe (Median, s) | testmovie1 d12 | testmovie1 b1 | testmovie2 d12 | testmovie2 b1 | testmovie3 d12 | testmovie3 b1 |
|---|---|---|---|---|---|---|
| up | 0,59 | 0,54 | 0,59 | 0,49 | 0,59 | 0,52 |
| loudnorm (dynamisch, 192k) | 1,19 | 1,19 ¹ | 1,14 | 0,94 | 1,13 | 0,97 |
| down | 0,62 | 0,55 | 0,56 | 0,55 | 0,57 | 0,56 |
| chain | 1,33 | **1,13** | 1,33 | **1,07** | 1,28 | **1,12** |
| chain CPU-s | 4,20 | 3,46 | 4,21 | 3,42 | 4,16 | 3,51 |
| Faktor chain gegen ref | 9,0× | **10,7×** | 9,2× | **11,5×** | 9,4× | **10,8×** |

¹ Streuung 1,06–1,31 s (bei d12 1,18–1,27 s).

e2e (`fastloud IN OUT`, 2 Pässe, alle Spuren), Wandzeit in s, Faktor gegen FFmpeg, CPU-Sekunden:

| Ausschnitt | ffmpeg | d12 | b1 | CPU-s ffmpeg / d12 / b1 |
|---|---|---|---|---|
| testmovie1 (1 Spur 5.1) | 25,90 | 2,59 (10,0×) | **2,26 (11,5×)** | 26,8 / 8,2 / 7,3 |
| testmovie2 (2 Spuren) | 28,34 | 4,17 (6,8×) | **3,26 (8,7×)** | 58,5 / 23,0 / 19,8 |
| testmovie3 (2 Spuren) | 26,05 | 4,05 (6,4×) | **3,49 (7,5×)** | 54,7 / 23,6 / 20,1 |

* B1 verkürzt die Kette um 13–20 % und senkt ihre CPU-Zeit um 16–19 %; e2e −13 % (1 Spur) bzw.
  −14–22 % (2 Spuren) bei 11–15 % weniger CPU-Zeit.
* Ergebnis gegen die FFmpeg-CLI: e2e **7,5–11,5×** schneller bei 2,7–3,7× weniger CPU-Zeit.
* Zwischenschritt: Die erste Fassung (`2a7f850`) machte `up` langsamer (0,58 → 0,67 s), weil das
  Verschränken der Kanäle über einen Iterator lief; die direkte Schleife (`7234c34`) brachte 0,48 s.

### Spur für Spur statt beide Spuren gleichzeitig (e2e, 2 Pässe, 1 Aufwärm- + 3 Läufe, Median)
`--audio all` gegen `--audio 0` und `--audio 1` nacheinander (jeder Einzellauf demuxt und muxt die ganze
Datei, die andere Spur wird kopiert; die Summe überschätzt einen echten Spur-für-Spur-Modus also etwas).
Direkt nach dem Bench gemessen, Load nur durch die eigenen Läufe.

| Ausschnitt / Binary | alle Spuren: Wand / CPU-s | Spur 0 + Spur 1: Wand / CPU-s | Differenz Wand / CPU |
|---|---|---|---|
| testmovie2 d12 | 4,12 / 23,8 | 2,34 + 2,29 = 4,63 / 17,5 | +12 % / −27 % |
| testmovie2 b1 | 3,48 / 20,0 | 2,08 + 2,04 = 4,12 / 15,2 | +18 % / −24 % |
| testmovie3 d12 | 4,08 / 23,5 | 2,35 + 2,36 = 4,71 / 17,6 | +15 % / −25 % |
| testmovie3 b1 | 3,53 / 19,9 | 2,20 + 2,10 = 4,30 / 15,6 | +22 % / −22 % |

* Nacheinander braucht ~22–27 % weniger CPU-Zeit; vermutlich, weil zwei gleichzeitige Spuren mit je
  fünf Stufen-Threads die 4 P-Kerne überbelegen (E-Kerne, Übergaben, Warten) – nicht einzeln gemessen. Die Wandzeit steigt um 12–22 %, weil eine einzelne
  Spur die Kerne nicht füllt: ihr kritischer Pfad ist der InMeter-Thread.
* Je kürzer dieser kritische Pfad wird (A1b), desto näher rückt Spur für Spur auch in der Wandzeit an
  den gleichzeitigen Lauf heran.

### Profil (ganzer Film testmovie2, Pass 1, `7234c34`, 20 s ab Sekunde 5)
| Thread (je Spur) | belegt M8 → M9 | größte Anteile M9 |
|---|---|---|
| InMeter (`r128_in`) | 94–97 % → 96 % | Fenstersummen (`acc_sq`) 79 %, K-Filter 9 %, `memmove` 7–8 %, Sample-Peak 3 % |
| loudnorm (+ `r128_out`-Übergabe) | 67–72 % → 53–54 % | `filter_frame` (Gain) 46–49 %, `detect_peak` 23–25 %, Limiter 14 %, `memmove` 12–13 % (vorher 30 %), `madvise` – (vorher 8 %) |
| up / down | 56–60 % → 48–51 % | Resampler-Kern 67 %, `swr_convert` 19 %, `multiple_resample` 5 %, `memmove` 5–6 % (vorher 14–15 %) |
| `r128_out`-Worker | 38–41 % → 41 % | Quadratsummen 63–64 %, K-Filter 25–28 %, Sample-Peak 7–9 % |
| Decoder/Demux | 9–28 % → 11–31 % | libavcodec, `content_hash` 8–9 % |

* `memmove` sinkt über alle Threads von 14,1 % auf 6,7 % der belegten Zeit, `madvise` (vorher 2,8 %)
  kommt im Profil nicht mehr vor.
  Der Rest im InMeter ist das Zusammensetzen von Chunks über Frame-Grenzen; diese Kopie bleibt, weil das
  Aufteilen von `add_frames` die Denormal-Flush-Punkte des K-Filters verschieben würde.
* Der kritische Pfad ist unverändert der InMeter-Thread (96 % belegt, davon 79 % Fenstersummen der
  3-s-Abfragen); loudnorm hat jetzt fast die Hälfte Leerlauf.

## M10 – Spur für Spur als Standard (D13) (2026-12-14)
Binary `work/verify/fastloud-1a9d19b` (Commit `fd3e212`; der Dateiname trägt den Hash vor dem
Umschreiben der Historie; SHA-1 7f5e92de…). Abnahme vor der Messung: synthetische Suite 119 identisch /
6 XFAIL / 0 Fehler, 8 Ausschnitt-Prüfungen identisch, ganze Filme (testmovie1, testmovie2, testmovie3)
identisch, dazu 5 Spurmodus-Prüfungen (beide Modi, `--audio 1,0`, 1 Pass) identisch, keine
Spool-Datei übrig. Logs `work/verify/{accept,film,bench}-tracks-1a9d19b*`, `film-1a9d19b-*`.

### Nacheinander gegen gleichzeitig (e2e `normalize`, 2 Pässe, `-I -16 --lra 11 --true-peak -1.5`)
Ausschnitte: je 1 Aufwärm- + 3 Läufe, Modi abwechselnd, Median. Ganzer Film: je 1 Lauf. Das Skript
wartete 30 min auf Load < 1,5; die Maschine blieb durch fremde Prozesse bei Load 3–4 (Start 4,16).
Die Werte sind nur innerhalb von M10 vergleichbar.

| Eingabe | nacheinander: Wand / CPU-s | gleichzeitig: Wand / CPU-s | Wand | CPU-Zeit |
|---|---|---|---|---|
| testmovie2 120 s (2 Spuren) | 3,86 / 14,3 | 3,39 / 18,9 | +14 % | −25 % |
| testmovie3 120 s (2 Spuren) | 4,02 / 14,6 | 3,50 / 19,3 | +15 % | −24 % |
| testmovie1 120 s (1 Spur) | 2,15 / 7,0 | 2,17 / 7,0 | ±0 | ±0 |
| testmovie2, ganzer Film (2 Spuren) | 195,3 / 757 | 160,7 / 1021 | +21 % | −26 % |

* Bestätigt D13: nacheinander spart ein Viertel der CPU-Zeit und kostet 14–21 % Wandzeit. Bei einer
  Spur sind beide Modi gleich (kein Spool).
* Der echte Modus liegt unter der Schätzung aus M9 (Summe zweier Einzelläufe 4,12 / 4,30 s), weil
  Demux und Mux nur einmal laufen; andere Zielwerte und Last, also nur grob vergleichbar.
