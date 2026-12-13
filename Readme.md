# FastLoud – High Performance Audio Normalization

## 1. Projektziel

Entwickle ein eigenständiges, plattformübergreifendes High-Performance-Tool zur Lautheitsnormalisierung von Audio- und Videodateien in Rust.

FastLoud spezialisiert sich ausschließlich auf:

- Demuxing
- Audio-Decoding
- Lautheitsanalyse und Normalisierung
- Audio-Encoding
- Muxing
- Unveränderte Übernahme aller nicht bearbeiteten Streams

Ziel ist eine erhebliche Beschleunigung gegenüber FFmpeg Loudnorm durch konsequente Ausnutzung moderner CPU- und GPU-Technologien.

**Gleicher Input, gleiche Parameter, gleicher Output – nur schneller.**

Zunächst muss das Ergebnis 1:1 dem originalen FFmpeg-Loudnorm entsprechen, um sämtliche Optimierungen zuverlässig überprüfen zu können.

## 2. Technische Grundlage

Verwende Rust als primäre Programmiersprache. C, Assembler und native GPU-Shader sind zulässig, sofern sinnvoll.

FastLoud benötigt kein externes FFmpeg-Kommandozeilenprogramm, sondern verwendet direkt:

- `libavformat` – Demuxing und Muxing
- `libavcodec` – Audio-Decoding und Encoding
- `libavutil` – Grundfunktionen
- `libswresample` – Resampling
- `libavfilter` – Loudnorm-Referenzimplementierung

Langfristig soll die eigene Normalisierungsengine ohne `libavfilter` auskommen.

Nicht benötigte FFmpeg-Komponenten sollen aus dem Build ausgeschlossen werden.

Unterstützte Plattformen sind macOS, Windows und Linux auf ARM64 und x86_64. Apple Silicon soll frühzeitig berücksichtigt werden.

## 3. Loudnorm-Kompatibilität

Verwende den originalen FFmpeg-Quellcode als verbindliche Referenz:

- https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/af_loudnorm.c
- https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/ebur128.c
- https://github.com/FFmpeg/FFmpeg/tree/master/libswresample
- https://ffmpeg.org/ffmpeg-filters.html#loudnorm

Fixiere einen konkreten FFmpeg-Commit.

Übernimm sämtliche Parameter, Standardwerte und Betriebsarten:

- Single-Pass und Two-Pass
- Lineare und dynamische Normalisierung
- Integrated Loudness
- Loudness Range
- True Peak
- K-Weighting und Gating
- Dynamischer Limiter
- JSON-Statistiken
- Automatische Normalisierungsentscheidungen

Unterstütze sämtliche vom Originalfilter unterstützten Sampleraten, Kanalbelegungen und Audioformate.

Zunächst muss ein unverändertes Referenzbackend funktionieren. Anschließend erfolgt die schrittweise Optimierung bzw. Portierung.

Der Standardmodus muss innerhalb derselben Referenz-, Hardware- und Build-Umgebung bitidentische PCM-Ergebnisse liefern. Abweichende Näherungsverfahren dürfen erst später als ausdrücklich aktivierbare Optionen ergänzt werden.

## 4. Performance-Optimierungen

Untersuche systematisch sämtliche Möglichkeiten zur Beschleunigung:

### CPU und Multithreading

- Parallele Verarbeitung unabhängiger Audiokanäle und Tonspuren
- Blockbasierte Parallelisierung
- Adaptive Thread-Pools
- Nutzung aller verfügbaren CPU-Kerne
- NEON, SVE, AVX2 und AVX-512
- Cache-Optimierungen
- Vermeidung redundanter Berechnungen
- Optimierte Floating-Point-Operationen

Filterzustände, Summationsreihenfolgen und zeitabhängige Berechnungen müssen im strikten Modus erhalten bleiben.

### GPU

Untersuche geeignete Compute-Backends:

- Metal
- CUDA
- Vulkan Compute
- DirectCompute
- Optional wgpu als gemeinsame Abstraktion

Besonders interessante GPU-Operationen:

- Oversampling auf 192 kHz
- Polyphase-Resampling
- FIR-Filter
- True-Peak-Erkennung
- Blockenergieberechnung
- Maximumsuche
- Gain-Multiplikation
- Parallele Reduktionen

Untersuche parallele IIR-Filterverfahren, Prefix-Scans und zustandsbasierte Blocktransformationen.

Beachte die fehlende native FP64-Unterstützung auf Apple-GPUs. Präzisionskritische Operationen müssen gegebenenfalls auf der CPU verbleiben.

Die GPU darf ausschließlich dann automatisch verwendet werden, wenn sie einen nachweisbaren Vorteil bietet und die geforderte Genauigkeit erreicht.

### Weitere Optimierungen

- Silent-Skipping unter vollständigem Erhalt der Filterzustände
- Kombination mehrerer Verarbeitungsschritte
- Vermeidung unnötiger Zwischenpuffer
- Zero-Copy
- Ringbuffer und Memory Pools
- Unified Memory auf Apple Silicon
- Asynchrone GPU-Verarbeitung
- Double-Buffering
- Effiziente PCM-Caching-Strategien für Two-Pass
- Vermeidung unnötiger Formatkonvertierungen
- Optimierung häufig verwendeter Sampleraten und Kanalbelegungen

Keine Optimierung darf ohne vorherige Validierung übernommen werden.

## 5. Verarbeitungspipeline

Entwickle eine effiziente, parallele Pipeline:

```text
Input
  |
Demuxer
  |
  +-- Video / Untertitel / Metadaten --------+
  |                                          |
  +-- Audio-Decoder                          |
         |                                   |
      FastLoud Engine                        |
      CPU / SIMD / GPU                       |
         |                                   |
      Audio-Encoder                          |
         |                                   |
         +-----------------------------------+
                            |
                          Muxer
                            |
                          Output
```

Demuxing, Decoding, Normalisierung, Encoding und Muxing sollen soweit möglich gleichzeitig erfolgen.

Verwende begrenzte Queues mit Backpressure und kontrolliertem Speicherverbrauch.

Bei Two-Pass-Verarbeitung muss die vollständige Analyse vor der endgültigen Normalisierung berücksichtigt werden.

Video-Streams dürfen nicht dekodiert oder neu encodiert werden.

Erhalte soweit vom Zielcontainer unterstützt sämtliche Metadaten, Kapitel, Untertitel, Anhänge, HDR-Informationen, Stream-Flags und die Audio-Video-Synchronisation.

Berücksichtige den möglichen Verlust objektbasierter Audioinformationen bei Dolby Atmos und DTS:X durch Audio-Neukodierung.

## 6. Bedienung und Integration

FastLoud soll sowohl als CLI als auch als eigenständige Rust-Library mit C-ABI verfügbar sein.

Beispiel:

```bash
fastloud input.mkv output.mkv \
    --lufs -16 \
    --true-peak -1.5 \
    --lra 11 \
    --audio all \
    --codec aac \
    --bitrate 384k \
    --backend auto \
    --passes 2 \
    --strict
```

Weitere Funktionen:

```bash
fastloud analyze input.mkv
fastloud demux input.mkv
fastloud mux video.mkv audio.flac
fastloud benchmark input.mkv
fastloud probe input.mkv
fastloud devices
```

Implementiere automatische Hardware-Erkennung, Backend-Auswahl, Fortschrittsanzeige und maschinenlesbare JSON-Ausgaben.

Der strikte Kompatibilitätsmodus ist standardmäßig aktiviert.

## 7. Validierung und Benchmarks

Erstelle frühzeitig eigene automatisierte Test- und Benchmark-Tools.

Diese sollen insbesondere:

- FFmpeg-Referenzausgaben erzeugen
- PCM-Daten bitweise vergleichen
- SHA-256-Prüfsummen vergleichen
- Abweichende Samples lokalisieren
- Interne Filterzustände vergleichen
- LUFS, LRA und True Peak überprüfen
- CPU- und GPU-Performance messen
- Flaschenhälse identifizieren
- Speicherverbrauch analysieren
- Container und unveränderte Streams überprüfen
- Automatisch Regressionstests ausführen

Verwende synthetische Testsignale, offizielle EBU-Testsignale, Musik, Sprache und mehrstündige Filme.

**Im Projektordner `Samples/` befinden sich Filme zum Testen.** Verwende diese für reale Referenzvergleiche, Regressionstests, Profiling und End-to-End-Benchmarks. Die Originaldateien in `Samples/` dürfen nicht verändert oder überschrieben werden. Speichere Testergebnisse und erzeugte Mediendateien separat.

Messe sowohl die reine Normalisierungsengine als auch die vollständige Medienverarbeitung.

Ein angestrebter Beschleunigungsfaktor von 5 bis 10 ist ein Forschungsziel, keine garantierte Eigenschaft. Entscheidend sind reproduzierbare Messergebnisse.

## 8. Agentenstrategie – Opus und Sonnet

**Opus übernimmt die vollständige Projektleitung, Architektur, Koordination und Qualitätskontrolle.**

Sonnet-Agenten sollen gezielt und parallel für unabhängige Aufgaben eingesetzt werden:

- Quellcodeanalysen
- Recherche bestehender Implementierungen
- Analyse mathematischer Algorithmen
- Identifikation von Performance-Flaschenhälsen
- SIMD-Optimierungen
- GPU-Shader-Entwicklung
- Analyse von Compiler-Ausgaben
- Implementierung einzelner Komponenten
- Erstellung von Testfällen
- Code-Reviews
- Benchmark-Auswertung

Bevorzuge jedoch die Erstellung spezialisierter, wiederverwendbarer Tools gegenüber wiederholten manuellen Analysen durch KI-Agenten.

Wenn eine Aufgabe deterministisch, automatisierbar oder wiederkehrend ist, soll grundsätzlich ein entsprechendes Tool oder Script entwickelt werden.

Beispiele:

- Automatischer PCM-Differenzanalysator
- Benchmark-Harness
- Performance-Profiler
- Automatischer Parameter-Sweep
- CPU/GPU-Kernel-Benchmark
- Regressionstest-Runner
- Filterzustands-Vergleich
- Automatischer Vergleich verschiedener Optimierungsvarianten
- Hardware- und Backend-Tester

Sonnet-Agenten können diese Werkzeuge entwickeln, ausführen und deren Ergebnisse analysieren.

Opus kontrolliert sämtliche relevanten Ergebnisse, Architekturentscheidungen und Codeänderungen. Sonnet-Agenten dürfen nicht eigenständig grundlegende Algorithmen, Genauigkeitsanforderungen oder Projektziele verändern.

Keine unkontrollierten Änderungen am Hauptbranch. Unabhängige Entwicklungsaufgaben möglichst isoliert durchführen.

**Opus entscheidet, Sonnet arbeitet zu, Tools messen und verifizieren.**

## 9. Arbeitsweise

Arbeite weitgehend eigenständig und zielorientiert.

- Recherchiere vorhandene Algorithmen und Open-Source-Projekte.
- Vermeide die Neuerfindung bereits optimierter Verfahren.
- Ermittle tatsächliche Flaschenhälse durch Profiling.
- Parallelisiere unabhängige Entwicklungsaufgaben.
- Verwirf nachweislich ineffiziente Ansätze.
- Automatisiere wiederkehrende Untersuchungen.
- Verifiziere jede einzelne Optimierung.
- Dokumentiere relevante Entscheidungen und Messergebnisse.
- Stelle keine unnötigen Rückfragen.
- Gib keine erfundenen Benchmark-Ergebnisse aus.

Untersuche insbesondere folgende Projekte:

- https://github.com/descriptinc/audiotools
- https://github.com/boris-kuz/jaxloudnorm
- https://github.com/adefossez/julius
- https://github.com/sdroege/ebur128

Beachte sämtliche Lizenzbedingungen.

## 10. Entwicklungsreihenfolge

1. Funktionierendes Grundprogramm mit originalem Loudnorm erstellen.
2. Automatisierte Referenztests und Benchmark-Tools entwickeln.
3. Tatsächliche Flaschenhälse analysieren.
4. Eigenständige Loudnorm-Engine mit bitidentischen Ergebnissen implementieren.
5. Speicherverwaltung und CPU-Verarbeitung optimieren.
6. SIMD und Multithreading implementieren.
7. GPU-Beschleunigung untersuchen und integrieren.
8. Adaptive Hardware- und Backend-Auswahl entwickeln.
9. End-to-End-Performance optimieren.
10. Plattformübergreifende Builds und Dokumentation erstellen.

Jede Entwicklungsstufe muss funktionsfähig und überprüfbar bleiben.

**FastLoud soll kein allgemeiner FFmpeg-Ersatz werden, sondern ein kompromisslos auf Lautheitsnormalisierung spezialisiertes High-Performance-Medienwerkzeug. Korrektheit vor Geschwindigkeit, Messungen vor Vermutungen und Automatisierung vor wiederholter manueller Analyse.**
