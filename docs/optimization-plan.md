# Optimierungsplan (Stand 2026-12-13, nach Stufe 2/3)

Grundlage: Messungen M5 (docs/measurements.md), Rechenmodell docs/loudnorm-algorithm.md,
Recherche docs/prior-art.md. Alle Prozentangaben sind gemessene Profilanteile; Beschleunigungen
unten sind **Erwartungen**, keine Messergebnisse – sie werden erst nach der Umsetzung gemessen.

## 1. Ausgangslage (gemessen)

* Kette pro Audiostream (dynamisch): ≈ 10× Echtzeit auf einem M1-Kern, FastLoud = ffmpeg-CLI (±3 %).
* Ende zu Ende 2 Pässe: FastLoud = ffmpeg-CLI (±2 %); 2:08-h-Film 26,6 min (M3).
* Zeitverteilung dynamischer Pass 2 (M5):

| Block | Anteil | seriell gebunden? |
|---|---|---|
| 3-s-Fenstersummen (Ein- und Ausgang) | 44 % | je Fenster eine FMA-Kette; Fenster untereinander unabhängig |
| 400-ms-Blöcke + 3-s-LRA-Fenster | ~16 % | dto. |
| K-Filter (IIR 4. Ordnung, Ein- und Ausgang) | 14 % | rekursiv je Kanal; Kanäle unabhängig |
| 192 → 48 kHz (swresample, double) | 14 % | nein (jede Ausgabe unabhängig) |
| 48 → 192 kHz (swresample, float, NEON) | 4 % | nein |
| Limiter | 3 % | ja, Zustandsautomat |
| Rest (Konvertierung, Gain, Decode, Encode) | ~5 % | Encode läuft heute im selben Thread |

* Linearer Modus: die Audioausgabe ist `Eingang × Konstante`; die gesamte loudnorm-Arbeit
  (K-Filter + Blöcke) ist Statistik. Engpass im Ende-zu-Ende-Lauf ist dort der nicht überlappte Encoder.

## 2. Was „bitidentisch“ konkret verlangt (D9)

Referenz ist FFmpeg 9.0.2 **wie gebaut** (arm64, clang, `-Os`, FMA-Kontraktion innerhalb von
Ausdrücken). Die eigene Engine muss reproduzieren:
* jede Summationsreihenfolge (Fenstersummen nach Ringpuffer-Slot, nicht nach Zeit),
* jedes fusionierte und jedes nicht fusionierte Multiply-Add genau an derselben Stelle
  (`f64::mul_add` in Rust explizit, sonst getrennt; Rust kontrahiert nie selbst),
* dieselben libm-Funktionen (`pow`, `log10`, `exp`, `tan`, `sin` aus der System-libm),
* die Aufrufgrößen von `add_frames` (Denormal-Flush am Aufrufende), Ringpuffer-Reset, Spezialfälle
  (kurze Eingänge, FINAL-Replay in `r128_in`), die Limiter-Eigenheiten (docs/loudnorm-algorithm.md §1.4),
* die swresample-Kernel: 48 → 192 kHz in float mit NEON-Lane-Reihenfolge, 192 → 48 kHz in double mit
  zwei 66-Glied-Ketten; Koeffizienten als aus dem Referenz-Build gedumpte Konstanten.

Auf x86/Linux ist die Referenz selbst anders (andere Kontraktion, AVX-Kernel, glibc-libm) und braucht
einen eigenen Referenzsatz (später).

## 3. Stufe 4 – eigene bitidentische Engine (`--backend native`)

Vorgehen: **erst treu portieren, dann optimieren.** Jede Teilstufe wird vor der nächsten bitgenau
verifiziert.

1. **Orakel für Teilstufen:** Testcrate, das die Objektdateien des eigenen FFmpeg-Builds
   (`work/ffmpeg/build-n9.0.2/libavfilter/ebur128.o` usw., `-Os` wie Homebrew) linkt und
   `ff_ebur128_*` direkt aufruft (die Funktionen sind in den dylibs nicht exportiert).
   Differenztests auf zufälligen, stillen, denormalen, 5.1/7.1/Mono-Signalen mit variierter
   Aufrufzerlegung; Dumps je Stufe (gefilterte Samples, Blockenergien, Histogramme, Gainverlauf).
2. **ebur128-Port** (K-Filter, Blöcke, Kurzzeit, Histogramme, LRA) skalar, mit den FMA-Mustern aus
   der Disassembly; Tabellen (Histogramm, K-Filter-Koeffizienten je Rate) gegen Referenz-Dumps.
3. **loudnorm-Port** (Zustandsautomat, Gauß-Glättung, Limiter) – zunächst mit swresample aus
   libswresample; Vergleich auf Filterebene (PCM-SHA-256) für dynamisch/linear/kurz/alle
   synthetischen Fälle.
4. **swresample-Kernel-Port** für die beiden verwendeten Konfigurationen (andere Raten/Formate
   bleiben bei libswresample).
5. Umschalten: `--backend native` wird Standard erst, wenn ffref, synth.py (39 Fälle) und alle drei
   Filme identisch sind; `reference` bleibt als Prüfpfad.

**Stand 2026-12-13:** Schritte 1–4 umgesetzt (`crates/fastloud-cref`, `native::ebur128`,
`native::loudnorm` mit libavfilter-Framing, `native::resample` für alle Float/Double-Konfigurationen
und Raten 8–192 kHz, nicht nur die zwei Konfigurationen). Differenztests gegen den C-Code: 78 Tests,
bitidentisch, einschließlich Mutationstests der FMA-Stellen. `--backend native` ist integriert (D11)
und auf allen drei Filmen identisch (M6). Schritt 5 (Standard) ist zurückgestellt: `native` ist noch
≈ 4–9 % langsamer (skalarer Upsampler ≈ 2,8× langsamer als die NEON-Assembly von libswresample);
`auto` wird `native`, sobald es messbar schneller ist.
Encoder-Thread (#1 unten) ist ebenfalls umgesetzt.

## 4. Stufe 5 – Optimierungen in gemessener Reihenfolge

Klasse A = bitidentisch durch Konstruktion (Details: docs/loudnorm-algorithm.md §6).

| # | Maßnahme | adressiert | Klasse |
|---|---|---|---|
| 1 | Encoder (und Decoder) je Stream in eigenen Thread; Pipeline-Überlappung | Encode ≈ 0,6 s/120 s im Pass 2; linearer Pass 2 1,94 → ~1,3 s (Erwartung) | A, unabhängig vom Backend, sofort machbar |
| 1b | Nativer Upsampler mit NEON-Intrinsics (`vfmaq_f64`) in exakt der Spur- und Summenreihenfolge des libswresample-Kernels; Downsampler-Kette prüfen | `up` 2,1 s → ≤ 0,75 s, `down` 2,1 → ≤ 1,86 s je 120 s (M6); Voraussetzung, damit `native` nicht langsamer ist | A |
| 2 | `r128_in` komplett vorab parallel berechnen (K-Filter, Blöcke, 3-s-Fenster hängen nur vom Eingang ab) | ~30 % aus dem kritischen Pfad | A |
| 3 | Gemeinsamer Präfix der 3-s-Fenster im selben Ringumlauf (identische Kette `[0,p)`) | halbiert Fensterarbeit (~15–20 %) | A |
| 4 | Kanäle als SIMD-Lanes (NEON f64×2) für K-Filter und Ketten, je Lane unveränderte Reihenfolge | Latenz → Durchsatz bei den seriellen Ketten | A |
| 5 | `r128_out` vom kritischen Pfad: asynchron, sobald `above_threshold == 1`; davor bis 10 Frames Verzögerung zulässig | bis ~30 % | A |
| 6 | Resampler blockweise/kanalweise parallel mit Überlappung | ~18 % | A |
| 7 | Limiter-Scan mit SIMD-Vorfilter | ~3 % | A |
| 8 | `r128_out` ganz weglassen, wenn keine Statistik gebraucht wird und `above_threshold == 1` bzw. linear | bis ~40 % im Pass 2 | B (Bedingung) |

**Stand 2026-12-14 (M7):** umgesetzt #1b (NEON-Resampler: `up` 0,58 s, `down` 0,54 s), #3 (Präfix-Cache),
#4 (Kanal-Lanes für K-Filter, Quadratsummen, Sample-Peak), #5 (`r128_out` auf eigenem Worker ab
`above_threshold == 1`) und eine Thread-Pipeline up → loudnorm → down. Ergebnis: loudnorm 9,2 → 1,5 s,
Kette 11,8 → 1,6 s (7,3×), e2e 5,5–6,9× schneller als die FFmpeg-CLI; alles bitidentisch.
Noch offen: #1 (Encoder/Decoder-Threads), #2 (`r128_in` vorab – jetzt der kritische Pfad im
loudnorm-Thread), #6 über Threads, #7, #8 (B).

**Profil 2026-12-14** (ganzer Film testmovie2, Pass 1, Threads, `work/profile/*stage5-tm2-threads`): beide
loudnorm-Threads sind zu 97–100 % belegt, alle anderen warten überwiegend. Anteile im loudnorm-Thread:
`r128_in.loudness_shortterm` (3-s-Fenster alle 100 ms) 38 %, `r128_in.add_frames` 18 %, Limiter 15 %,
Gain-Schleife 14 %, Kopien/`malloc` (große Puffer → `madvise`) ~10 %. Daraus:
* #2 (A1) als eigene Pipeline-Stufe vor loudnorm (Messwerte je Chunk über einen Seitenkanal,
  `r128_in` geht am Ende für den Flush-Frame an loudnorm zurück) – erledigt (M8).
* Danach ist die `r128_in`-Stufe der Engpass (~56 % des heutigen Threads); die Fenstersummen sind je
  Fenster unabhängige Ketten und ließen sich auf mehrere Threads verteilen (A1b).
* Puffer wiederverwenden statt je Chunk neu anlegen (spart `malloc`/`madvise` und Kopien).

**Stand 2026-12-14 (M8):** umgesetzt #2 (A1: `r128_in` als eigene Stufe, Kette 1,60 → 1,20 s) und D12
(Pass 2 spielt die Eingangsmessung von Pass 1 ab, `r128_in` entfällt dort). e2e 6,9–10,6× schneller als
die FFmpeg-CLI, alles bitidentisch. Profil M8: Engpass ist der InMeter-Thread (Fenstersummen ~74 %);
zwei Spuren sind CPU-begrenzt (~6 belegte Kerne). Nächste Schritte nach Hebel:
* B1 Kopien und Pufferwechsel abbauen (`memmove`/`madvise` ~17 % der CPU-Zeit, im loudnorm-Thread 38 %):
  Framer-FIFO mit Leseposition statt Verschieben, Puffer-Pool für die 192-kHz-Frames. Klasse A, senkt
  die CPU-Zeit und hilft damit vor allem bei mehreren Spuren.
* A1b Fensterabfragen auf mehrere Threads verteilen (je Abfrage unveränderte Kette über eine zeitlineare
  Kopie des Rings). Verkürzt den kritischen Pfad bei einer Spur; kostet etwas CPU.
* Danach Gain-Schleife/`detect_peak` und Limiter (#7).

**Stand 2026-12-14 (M9):** umgesetzt B1 (Frame-Referenzen im Framer, Puffer-Pool für die 192-kHz-Frames,
wiederverwendete Resampler-Puffer). Kette −13–20 %, e2e 7,5–11,5× schneller als die FFmpeg-CLI bei
2,7–3,7× weniger CPU-Zeit, alles bitidentisch. Profil M9: InMeter-Thread 96 % belegt, davon 79 %
Fenstersummen; loudnorm nur noch 53 % belegt. Spur für Spur statt gleichzeitig: −22–27 % CPU-Zeit,
+12–22 % Wandzeit (M9). Nächster Schritt:
* A1b, geänderter Ansatz: verzögerte, verschränkte 3-s-Abfragen statt weiterer Threads. Jede Abfrage
  ist die Kette `[0, p)` (Präfix-Cache) und danach `[p, N)` über die noch alten Ring-Slots. Diese Slots
  werden erst in den folgenden Schritten überschrieben; alle offenen Abfragen eines Ringumlaufs lesen
  sie in derselben Reihenfolge. Statt jede Kette sofort allein zu rechnen (latenzgebunden, eine FMA-Kette
  je Kanalpaar), rückt vor jedem Überschreiben eines 100-ms-Blocks jede offene Kette über genau diesen
  Block vor – bis zu 30 unabhängige Ketten in einer Schleife, Daten nur einmal geladen. Jede einzelne
  Kette bleibt in Reihenfolge und Startwert unverändert (bitidentisch, Klasse A). Preis: Die Messwerte
  eines Chunks stehen erst am Ende des Ringumlaufs fest (bis 3 s später); der InMeter hält die Frames
  so lange zurück, damit die Warteschlangen begrenzt bleiben. Die Histogramm-Abfragen (`global`,
  `relative_threshold`, `range`) werden dann je Chunk in der alten Reihenfolge nachgerechnet. Erwartung:
  weniger CPU-Zeit und kürzerer kritischer Pfad zugleich – hilft auch Spur für Spur.
* Danach 400-ms-Blöcke diagonal verschränkt (4 Ketten je Block, ohne Verzögerung) und Gain/Limiter (#7).
* Nach A1b (Entscheidung 2026-12-14): GPU-Machbarkeitstest (Readme Stufe 7), gemessen statt geschätzt.
  Fragen: (a) Gibt es im strikten Pfad einen GPU-Teil mit messbarem Vorteil? Kandidaten nur
  reihenfolgeunabhängige oder float32-exakte Operationen (Peak-Maxima, Resampler-Kern in float32 mit
  fester FMA-Reihenfolge, ohne Fast-Math). (b) Was bringt ein nicht-strikter float32-Pfad auf Metal
  (K-Filter als Scan, Fenstersummen) für Stapelbetrieb, und wie weit weicht er von FFmpeg ab?
  Ergebnis: Messung mit Transferkosten gegen die CPU-Stufen, Entscheidung als D-Eintrag.


**Stand 2026-12-15 (M11):** umgesetzt A1b (verzögerte, verschränkte 3-s-Abfragen), laufende
400-ms-Ketten und D15 (Warteschlange nach Samples hinter dem verzögerten Eingangsmesser, Rückhalt im
Muxer für eine zeitunabhängige Paketreihenfolge). Kette −29–34 % gegen M10 (15,8–16,0× gegen
`reference`), e2e 7,9–13,6× schneller als die FFmpeg-CLI bei 4,1–4,3× weniger CPU-Zeit, alles
bitidentisch. GPU-Machbarkeitstest gemessen, Entscheidung D14: kein GPU-Teil im Standardpfad.
Profil M11: kritischer Pfad ist jetzt der loudnorm-Thread (99,6 % belegt: Gain-Schleife 42 %,
`detect_peak` 31 %, Limiter 18 %), dahinter der Aufwärts-Resampler (82 %) und der Eingangsmesser (66 %).
Nächste Schritte nach Hebel:
* #7 Gain-Schleife, `detect_peak` und Limiter: SIMD-Vorfilter für die Peak-Suche, Gain-Anwendung
  vektorisiert (je Sample unveränderte Operation), Kopien im Limiter-Puffer (`memmove` 8 %) abbauen.
* Danach #6, sobald der Aufwärts-Resampler begrenzt: Kanäle auf zwei Threads (bitgleich, CPU).
* Offen aus M11: bekannte Abweichung bei früh endenden Audiospuren (D7), Speicher der zurückgehaltenen
  192-kHz-Frames (float32 statt double ablegen, wo verlustfrei).

**Stand 2026-12-15 (M12):** #7 umgesetzt: Gain-Rampe, Peak-Vorfilter (Blöcke von 32 Frames ohne
Wert über der Decke werden übersprungen) und Ausgabe-Klemme des Limiters mit NEON, je Wert gleiche
Operationen. loudnorm-Stufe 1,45–1,51× schneller, Kette −6–11 % Wandzeit und −18 % CPU-Zeit, e2e
−16–17 % CPU-Zeit; ganze Filme bitidentisch. Profil M12: loudnorm nur noch 45 % belegt, kritischer
Pfad ist der Aufwärts-Resampler (99 %). Nächste Schritte:
* #6 Aufwärts-Resampler: Kanäle auf zwei Threads (eigener Resampler je Hälfte; Zustand hängt nur von
  den Framegrößen ab), Ausgabe direkt in den gepackten Frame.
* Danach Eingangsmesser (82 %) und Decoder (73 %); im loudnorm-Thread bleibt vor allem `memmove`
  (18 %, Chunk-Zusammenbau und Ring).

**Stand 2026-12-15 (M13):** #6 umgesetzt: zweite Hälfte der Kanäle mit eigenem Resampler in einem
Hilfsthread, bis zu 8 Frames versetzt, Zusammenführen direkt in den gepackten Frame; bitidentisch.
Stufe 1,6–1,7× schneller, in beiden Pässen aber nur −6 % e2e-Wandzeit bei +8–11 % CPU-Zeit. Darum nur
in der Analyse (D16): −4–5 % Wandzeit, +5 % CPU-Zeit. In Pass 2 begrenzt der AC3-Encoder (99 %),
dahinter der Abwärts-Resampler (88 %). Nächste Schritte:
* Pass 1 der nächsten Spur neben dem Encoder-gebundenen Pass 2 der vorigen (nur bei mehreren Spuren).
* Eingangsmesser und Decoder in Pass 1; `memmove` im loudnorm-Thread; Abwärts-Resampler aufteilen erst,
  wenn der Encoder nicht mehr begrenzt.

Danach verbleibender serieller Kern: Gain-Regler (1 `pow` je 100 ms), Gain-Anwendung, Limiter,
`r128_out` bis zum Umschalten. Ob das Forschungsziel 5–10× erreicht wird, entscheidet die Messung
nach #1–#6 (Amdahl: der serielle Rest bestimmt die Grenze).

## 5. Später / nur nicht-strikt

* Klasse C (eigener Schalter, nie Standard): laufende Summen/Prefix-Sums für Fenster, float32-DSP,
  FFT/polyphase-Oversampling, schnellere `log10`/`pow`. Messen, wie oft `%.2f`-Statistik und PCM
  vom strikten Modus abweichen.
* GPU: gemessen (M11), kein Teil im Standardpfad (D14). Bitgleich möglich nur für den
  float32-Aufwärts-Resampler (mit Subnormal-Prüfung, Stapel ≥ 64 Frames); float32-DSP auf der GPU
  höchstens im nicht-strikten Modus.
* x86-/Linux-Referenzsatz, CI.

## 6. Risiken

* Entwurfszeit-Code (K-Filter-Design, swr-Filterbank, `av_bessel_i0`) könnte im Homebrew-Binary anders
  kontrahiert sein als im eigenen Build ⇒ Konstanten gegen Homebrew-Ergebnisse (Golden-Tests) prüfen.
* libm: Rust ruft auf macOS dieselbe System-libm; andere Plattformen ⇒ eigener Referenzsatz.
* Limiter- und Chunking-Eigenheiten sind leicht falsch zu portieren ⇒ Teilstufen-Orakel zuerst.
