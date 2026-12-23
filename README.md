# recorder

Wielościeżkowy magnetofon i mikser dla zespołu grającego w sieci LAN - Rust, Linux,
PipeWire/JACK. Muzycy (looper albo dowolny program przez `lanbridge`) wysyłają dźwięk do
recordera; realizator nagrywa 16 ścieżek, miksuje i odsyła każdemu jego miks odsłuchowy.

Status: **etap 7c** - protokół audio (`crates/netaudio`), mostek JACK ↔ sieć
(`crates/lanbridge`), DSP i efekty (`crates/dsp`), silnik nagrywania, odtwarzania
i miksera (`crates/engine`) oraz aplikacja `recorder` z konsolą, odsłuchami muzyków
i osią czasu do wstępnej edycji (bloki, kopie i nazwy ścieżek, etykiety), projekty
wybierane w oknie. Dalej: eksport miksu do pliku (7d).
Założenia i plan: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
protokół: [docs/PROTOCOL.md](docs/PROTOCOL.md).

Program dla muzyka bez wiersza poleceń (sam znajduje recorder w sieci):
[acompanion](https://github.com/sybir6502/acompanion); dla gitarzysty, z efektami:
[gcompanion](https://github.com/sybir6502/gcompanion).

Uwaga: wszystkie programy muszą mówić tą samą wersją protokołu (teraz 4) - po aktualizacji
przebuduj `lanbridge` także na komputerach muzyków.

## Wymagania

Rust (stable), nagłówki JACK (`libjack-jackd2-dev`) i `pipewire-jack`. Okno wyboru
katalogu w recorderze korzysta z portalu pulpitu (`xdg-desktop-portal`, w Ubuntu jest
domyślnie).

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
`--name <nazwa muzyka>` (domyślnie nazwa komputera), `--no-connect`, `--no-gui`, `--quiet`.

Mostek otwiera okno: na górze stan połączenia, po lewej dwa suwaki - „Miks” (to, co
przysyła drugi komputer albo recorder) i „Ja” (własne wejścia od razu na wyjście, bez
opóźnienia sieci; 0 dB = słyszysz siebie). Gdy mostek gra z recorderem, po prawej jest
lista ścieżek z Twojego miksu odsłuchowego: każdą możesz przyciszyć (do -30 dB) albo
wyłączyć, „Wszystko jak u realizatora” cofa zmiany. Własne ścieżki są wyszarzone - te
słyszysz suwakiem „Ja”.

Bez ekranu (`--no-gui`) mostek co sekundę wypisuje w terminalu: pakiety/s i pasmo, wypełnienie bufora i jego cel, różnicę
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

## recorder

Nagrywa i miksuje do 16 ścieżek z wejść karty i z sieci (od `lanbridge` albo loopera):

```bash
pw-jack target/release/recorder
```

Bez parametru recorder otwiera ostatni projekt (zapamiętany w
`~/.config/recorder/config.json`), a gdy go nie ma - okno nowego projektu: nazwa, miejsce
(domyślnie `~/Nagrania`, „Wybierz…” otwiera okno wyboru katalogu), lista ostatnich projektów
i „Otwórz istniejący…”. Projekt to katalog z nagraniami i plikiem `session.json`. Katalog
można też podać wprost: `pw-jack target/release/recorder ~/Nagrania/proba`.

W programie przycisk z nazwą projektu (pod zegarem) otwiera menu: „Nowy projekt…”, „Otwórz
projekt…” i ostatnie projekty. Zmiana projektu zapisuje bieżący i uruchamia recorder od nowa
z wybranym (krótka przerwa w dźwięku; w czasie nagrywania nie da się zmienić projektu).

Opcje: `--name` (nazwa klienta JACK), `--no-connect`.

Ikona okna (konsoleta z przyciskiem nagrywania, `crates/recorder/assets/`): pod X11 pokazuje
się sama, a pod Waylandem pulpit bierze ją z pliku `recorder.desktop` - instaluje go raz
`crates/recorder/assets/install-icon.sh` (do `~/.local/share`).

### Sesja (projekt)

Katalog projektu powstaje sam, razem z plikiem `session.json`; miks, efekty, odsłuchy,
bloki na osi czasu i etykiety zapisują się w nim same. Domyślnie ścieżki 1-2 to pierwsze
wejścia karty, a ścieżki 3-10 to strumienie stereo z sieci: port 9501 → ścieżki 3-4,
9502 → 5-6, 9503 → 7-8, 9504 → 9-10. Muzyk wysyła więc na `adres-recordera:9501` itd.,
np. `lanbridge --send 192.168.1.20:9502 --inputs 2`. Przypisanie zmienisz w `session.json`.

Każde podejście trafia do `take-NNN/track-NN.wav` (WAV float32, jeden plik na ścieżkę,
gotowe do otwarcia w DAW). Nagrania są „suche” (przed miksem) i wyrównane czasowo
(opóźnienie wejścia jest odejmowane); nagranie muzyka z sieci ląduje tam, gdzie grał
względem tego, co słyszał, bez względu na opóźnienie sieci. Edycja na osi czasu nie
zmienia plików.

Przycisk „Wyczyść…” obok nazwy projektu zaczyna go od nowa (po potwierdzeniu): nagrania
trafiają do kosza, skąd można je odzyskać, a miks, efekty, odsłuchy, zakres wstawki,
bloki i etykiety wracają do domyślnych, numeracja podejść zaczyna się od 1. Przypisanie
wejść zostaje.

### Transport

Na górze: ⏮ (na początek), ▶/■ (odtwarzanie, spacja), Nagrywaj (R), zegar utworu; pod
spodem suwak osi czasu (przeciągnięcie przewija), stan wejść sieciowych i ostrzeżenia.
Nagrywaj w stopie zaczyna od bieżącego miejsca i od razu odtwarza to, co już nagrane -
tak się dogrywa kolejne ścieżki. Jak w magnetofonie: przy odtwarzaniu ścieżki grają
swoje nagrania (także uzbrojone), a wejście na żywo słychać w stopie i na nagrywanych
ścieżkach podczas nagrywania.

Obok zegara: tempo sesji (BPM) i metrum (ćwierćnuty w takcie). Zapisują się w sesji
i trafiają do muzyków; instrumenty, które to umieją (np. LFO kcompanion), grają w tym
tempie. Przy zegarze widać też miejsce w taktach („takt 17.3”: takt 17, trzecia
ćwierćnuta).

**Siatka taktów** (przycisk obok wstawki) rysuje takty i ćwierćnuty w tempie sesji na
pasku położenia i na osi czasu; takt 1 zaczyna się w 0:00. Im mniejsze powiększenie, tym
rzadsze kreski: najpierw znikają ćwierćnuty, potem zostaje co 2., 4., 8. takt.
**Przyciągaj do taktu** (domyślnie wyłączone) przenosi na początek najbliższego taktu
przewijanie, zakres wstawki (I, O) i zaznaczany na osi fragment; przesuwanie i przycinanie
bloków działa dalej dowolnie. Oba ustawienia zapisują się w sesji.

### Wstawka (punch-in)

„Od tu” (I) i „Do tu” (O) ustawiają zakres w bieżącym miejscu, przycisk z czasami go
włącza i wyłącza (zakres widać na osi czasu na czerwono). Nagrywaj zaczyna wtedy 2 s
przed zakresem i kończy 0,5 s po nim; uzbrojone ścieżki słychać na żywo tylko w zakresie,
a poza nim ich dotychczasowe nagranie. Nowe nagranie zastępuje stare tylko w zakresie,
z płynnym przejściem na granicach. Usunięcie bloku wstawki z osi czasu cofa wstawkę.

### Oś czasu

Przełącznik „Konsola / Oś czasu” pod wstawką. Oś czasu pokazuje wiersz na ścieżkę
z nagraniami jako blokami (z przebiegiem fali). Każde nagrywanie dodaje nowe bloki na
nagrywanych ścieżkach; nowszy blok przykrywa starszy tam, gdzie się nakładają. Kliknięcie
w tło przenosi tam odtwarzanie; zmiany słychać od razu, także w trakcie odtwarzania.

- **Widok**: Ctrl+kółko powiększa wokół myszy (aż do milisekund), suwak powiększenia
  wokół głowicy, „Całość” pokazuje cały utwór. Suwak „wysokość” zmienia wysokość
  wierszy, a kliknięcie nazwy ścieżki powiększa tylko ją.
- **Bloki**: kliknięcie zaznacza blok, przeciągnięcie przesuwa go po osi (z Shift całe
  podejście, żeby ścieżki nagrane razem się nie rozjechały), przeciągnięcie krawędzi
  przycina go od początku albo od końca. Prawy przycisk na bloku: „Usuń z osi” (nagranie
  zostaje na dysku), „Na wierzch”; prawy przycisk w pustym miejscu wiersza wstawia
  z powrotem dowolne podejście tej ścieżki w jego pierwotnym miejscu.
- **Podział**: S dzieli zaznaczony blok w miejscu głowicy (bez zaznaczenia: bloki
  klikniętej ścieżki); podzielone części grają dalej bez żadnej zmiany brzmienia.
- **Zaznaczenie fragmentu**: przeciągnięcie po tle zaznacza fragment czasu na jednej albo
  kilku ścieżkach. Prawy przycisk w zaznaczeniu: „Przytnij do zaznaczenia”, „Wytnij
  zaznaczony fragment” (Delete), „Kopiuj” (Ctrl+C), „Podziel na granicach”, „Ustaw jako
  zakres wstawki”. Escape zdejmuje zaznaczenie.
- **Kopiowanie**: Ctrl+C kopiuje zaznaczony blok (w menu także „Kopiuj całe podejście”),
  Ctrl+V wkleja w miejscu głowicy na ścieżkę klikniętą ostatnio (można więc powielić
  fragment na innej ścieżce), Ctrl+D powiela blok zaraz za nim, Delete usuwa go z osi.
  W menu pustego miejsca jest też „Wklej tutaj”. Kopia nie zajmuje miejsca na dysku -
  gra ten sam plik.
- **Nazwy ścieżek**: dwuklik na nazwie ścieżki (na osi czasu albo w konsoli) albo „Zmień
  nazwę…” pod prawym przyciskiem nadaje jej własną nazwę, np. „Wokal Ani” (do 40 znaków;
  Enter zapisuje). Pusta nazwa przywraca domyślną: wejście albo imię muzyka. Nazwy widać
  też u muzyków w `lanbridge`; kopia nazwanej ścieżki to „<nazwa> (kopia)”. „Wyczyść…”
  zostawia nazwy ścieżek z wejściem.
- **Kopia ścieżki**: „Duplikuj ścieżkę” pod prawym przyciskiem na nazwie ścieżki (na osi
  czasu) albo na jej numerze (w konsoli) kopiuje ją na pierwszą wolną ścieżkę bez wejścia
  (domyślnie 11-16): z blokami, etykietami i ustawieniami paska. Kopia („kopia 3”) gra te
  same pliki i nie zajmuje miejsca na dysku; można ją edytować, przesuwać i ustawić
  inaczej (np. panoramę), ale nie nagrywać. Przydaje się do układania harmonii i fraz
  z jednego nagrania. „Usuń kopię” zwalnia ścieżkę.
- **Etykiety**: „Dodaj etykietę tutaj” w menu pod prawym przyciskiem (na bloku albo
  w pustym miejscu) albo L (w miejscu głowicy, na klikniętej ścieżce) dodaje notatkę -
  pomarańczowy kwadracik u góry wiersza; po najechaniu pokazuje tekst. Kliknięcie otwiera
  edycję (Zapisz - także Ctrl+Enter, Usuń, Anuluj), przeciągnięcie przesuwa, a prawy
  przycisk daje „Edytuj…” i „Usuń etykietę”.

### Konsola

Pasek na ścieżkę:

- przycisk ● uzbraja ścieżkę do nagrywania;
- pasek pod nim to poziom nagrywanego sygnału z lampką przesterowania;
- wzmocnienie wejściowe i odwrócenie fazy (Ø);
- bramka szumów: G włącza ją, obok jest próg (−80…−10 dB). Bramka wycisza ścieżkę,
  gdy sygnał jest cichszy od progu (szum, przesłuchy między frazami). G świeci na
  zielono, gdy przepuszcza, a ciemnieje, gdy wycisza. Działa w miksie i odsłuchach;
  nagranie zostaje bez zmian;
- kompresor: C włącza go, obok próg (dBFS) i stosunek (np. 4:1 - 4 dB ponad progiem
  dają 1 dB). Ścisza głośne fragmenty i sam podnosi całość, żeby po włączeniu było
  podobnie głośno. Pomarańczowy pasek pod spodem pokazuje, ile ścisza. Nagranie
  zostaje bez zmian;
- EQ otwiera korektor ścieżki;
- panorama;
- wysyłki na efekty: P (pogłos) i E (echo), w dB po suwaku; „–” to wyłączona,
  przeciągnięcie w górę ją włącza, dwuklik wyłącza;
- M (wycisz), S (solo);
- suwak ze wskaźnikiem po suwaku.

Dwuklik zeruje suwak i panoramę. Master ma swój korektor, suwak i limiter, który
nie przepuszcza nic ponad −1 dBFS. Wyjścia `out_L`/`out_R` niosą miks i są podłączone
do karty.

### Efekty

Obok mastera są powroty efektów, Pogłos i Echo - suwak, wyciszenie i „Ustaw”, które
pokazuje ustawienia efektu na dole (pogłos: wielkość sali, czas, tłumienie wysokich;
echo: czas, powtórzenia, barwa, ping-pong). Efekty słychać też w miksach odsłuchowych;
w widoku „Odsłuch: <muzyk>” suwak powrotu ustawia ich poziom u tego muzyka.

### Korektor

Na dole korektor wybranego paska (albo ustawienia wybranego efektu):

- wykres charakterystyki z uchwytami pasm 1-4: przeciąganie zmienia częstotliwość
  i wzmocnienie, kółko myszy szerokość, a dwuklik zeruje pasmo;
- uchwyty HP i LP filtrów obcinających;
- 10 pasm graficznych;
- pola liczbowe pasm.

### Odsłuchy muzyków

Każdy muzyk dostaje z powrotem swój miks odsłuchowy: miks główny bez własnych ścieżek
(siebie słyszy lokalnie). Przychodzi sam na wyjścia jego `lanbridge`, nic nie trzeba
ustawiać. Realizator poprawia go w konsoli: przełącznik „Odsłuch: <muzyk>” nad paskami
pokazuje suwaki jako wysyłki do miksu tego muzyka (dwuklik wraca do domyślnej, „Jak miks
główny” cofa wszystkie), a pod suwakiem widać przyciszenia ustawione przez muzyka.

### Skróty klawiszowe

| Klawisz | Działanie |
|---|---|
| Spacja | odtwarzanie / stop |
| R | nagrywanie |
| I / O | początek / koniec zakresu wstawki w bieżącym miejscu |
| S | podział bloku w miejscu głowicy |
| L | etykieta w miejscu głowicy |
| Ctrl+C / Ctrl+V / Ctrl+D | kopiuj / wklej / powiel |
| Delete | usuń blok z osi albo wytnij zaznaczony fragment |
| Escape | zdejmij zaznaczenie |
| Ctrl+Enter | zapisz etykietę |
| Ctrl+kółko | powiększenie osi czasu wokół myszy |
| Shift+przeciąganie | przesuwanie całego podejścia |
