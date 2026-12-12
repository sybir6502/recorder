# recorder

Wielościeżkowy magnetofon i mikser dla zespołu grającego w sieci LAN - Rust, Linux,
PipeWire/JACK. Muzycy (looper albo dowolny program przez `lanbridge`) wysyłają dźwięk do
recordera; realizator nagrywa 16 ścieżek, miksuje i odsyła każdemu jego miks odsłuchowy.

Status: **etap 1** - protokół audio (`crates/netaudio`) i mostek JACK ↔ sieć
(`crates/lanbridge`). Założenia i plan: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
protokół: [docs/PROTOCOL.md](docs/PROTOCOL.md).

## Wymagania

Rust (stable), nagłówki JACK (`libjack-jackd2-dev`) i `pipewire-jack`.

## lanbridge

Wysyła wejścia (porty `in_N`) na inny komputer i odtwarza odebrany strumień na `out_N`.
Porty łączysz w qpwgraph z dowolnym programem; bez `--no-connect` mostek sam podłącza
pierwsze wejścia i wyjścia karty.

```bash
cargo build --release
```

Komputer A (gitara, 192.168.1.10) wysyła 2 kanały do B i słucha tego, co przyśle B:

```bash
pw-jack target/release/lanbridge --send 192.168.1.20:9500 --inputs 2
```

Komputer B (192.168.1.20) odwrotnie:

```bash
pw-jack target/release/lanbridge --send 192.168.1.10:9500 --inputs 2
```

Bufor odbioru mostek dobiera sam do kwantu JACK obu stron (także gdy PipeWire zmieni go
w trakcie). Opcje: `--listen 0.0.0.0:9500` (adres odbioru), `--outputs 2`, `--buffer-ms 2`
(zapas na wahania sieci; na Wi-Fi 20-30), `--format f32|s24`,
`--latency <próbki>` (opóźnienie wejście+wyjście do pola `heard`; domyślnie wg JACK),
`--name`, `--no-connect`, `--quiet`.

Co sekundę mostek wypisuje: pakiety/s i pasmo, wypełnienie bufora i jego cel, różnicę
zegarów kart (ppm), zgubione i spóźnione pakiety, braki ramek, ramki ukryte (zgubione
fragmenty są zastępowane powtórzeniem dźwięku sprzed luki, bez trzasków), ponowne
synchronizacje, RTT i xruny. Przez pierwsze 0,25 s po przyjściu strumienia wyjście jest wyciszone (ustawianie
bufora).
Przy stałym `braki` i `resync` (nie rosną) połączenie jest czyste.

Wątki sieciowe mostek uruchamia z priorytetem czasu rzeczywistego (przez rtkit albo
bezpośrednio); jeśli się nie da, ostrzega przy starcie. Naprawa: `sudo usermod -aG pipewire
$USER`, potem wyloguj się i zaloguj ponownie.

Wskazówki: kabel zamiast Wi-Fi, mały kwant (np. 48 kHz, 64-128 ramek); częstotliwości na
obu komputerach muszą być równe (mostek ostrzega). Obie strony muszą mieć tę samą wersję
protokołu (pakiety innej wersji są odrzucane).
