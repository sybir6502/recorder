# Architektura

Wielościeżkowy magnetofon i mikser dla zespołu grającego w sieci LAN. Muzycy (looper,
dowolne programy przez mostek JACK) wysyłają dźwięk do recordera; realizator nagrywa,
miksuje i rozsyła każdemu muzykowi jego miks odsłuchowy. Linux (PipeWire przez API JACK), Rust.

## Założenia

- **Recorder to osobna maszyna i główny zegar.** Taktuje próbki (jego karta dźwiękowa),
  tempo i transport. Węzły dopasowują się do niego.
- **Magnetofon wielościeżkowy.** 16 ścieżek: nagrywanie, odtwarzanie, dogrywanie na
  kolejnych ścieżkach przy odsłuchu nagranych, punch-in/out, eksport ścieżek (WAV) do DAW.
- **Nagrywamy „na sucho”.** Na dysk trafia sygnał przed wzmocnieniem, korektorem i efektami;
  cały miks jest niedestrukcyjny i może się zmieniać po nagraniu.
- **Nagranie w czasie muzyka.** Muzyk gra do tego, co słyszy w słuchawkach; nagranie ląduje
  w miejscu osi czasu, które wtedy słyszał - z dokładnością do próbki, bez ręcznej kompensacji
  (szczegóły w „Model czasu”).
- **Odsłuch szybki, nagranie bezstratne.** Strumień na żywo ukrywa zgubione pakiety;
  nagranie jest uzupełniane retransmisjami (NACK), bo może przyjść z opóźnieniem.
- **Tylko kabel do grania na żywo.** Wi-Fi działa, ale z dużym buforem - do nagrywania,
  nie do odsłuchu.

## Sieć

```
 węzeł: a/g/kcompanion / lanbridge              recorder (osobna maszyna, zegar)
┌──────────────────────────┐   audio UDP   ┌────────────────────────────────────┐
│ wejścia → nadajnik ───────┼──────────────▶│ odbiornik → ścieżki 1-16 → dysk     │
│                           │               │             ↓                       │
│ odbiornik ◀── miks ───────┼◀──────────────│ mikser: suwaki, korektor, efekty    │
│   + własny instrument     │               │   → miks główny (realizator)        │
│   (lokalnie, 0 opóźnienia)│   sterowanie  │   → miksy odsłuchowe (po 1 na węzeł)│
│ suwaki: „miks” / „ja”     │◀────UDP──────▶│ sesja, transport, tempo, przyciszenia│
└──────────────────────────┘               └────────────────────────────────────┘
```

- **Audio**: własny protokół na UDP (`docs/PROTOCOL.md`), jeden pakiet na okres JACK,
  bez kompresji (16 kanałów × 48 kHz × 32 bity ≈ 25 Mbit/s). Pole formatu zostawia miejsce
  na Opus (praca przez internet - później).
- **Sterowanie**: komunikaty UDP w tym samym gnieździe co dźwięk (od etapu 4: nazwa węzła,
  przyciszenia odsłuchu, lista ścieżek; od wersji 4 protokołu stan transportu i tempo
  sesji), stan wysyłany w całości co sekundę (transport: przy zmianie i co 0,5 s).
- **Odnajdywanie**: recorder co sekundę rozgłasza w sieci lokalnej (UDP 9499) nazwę
  projektu i swoje wejścia sieciowe z informacją, które są zajęte i przez kogo. Węzeł
  `acompanion` (osobne repozytorium, program dla muzyka) sam znajduje recorder i wolne
  wejście; `lanbridge` dostaje adres z wiersza poleceń. Ogłoszenia i stan transportu
  wysyła osobny wątek recordera (`announce.rs`), niezależny od okna: okno zminimalizowane
  lub ukryte (Wayland) nie jest odświeżane, więc jego pętla nie może tego robić.
- **Wątki**: gniazda obsługują osobne wątki; callback JACK widzi tylko kolejki `rtrb`.
  Wątki sieciowe mają priorytet czasu rzeczywistego tuż pod wątkiem audio (`netaudio::rt`):
  `SCHED_FIFO`, gdy pozwala `RLIMIT_RTPRIO` (np. grupa `pipewire`), w przeciwnym razie
  przez RealtimeKit (`busctl`) - tak jak PipeWire dla swoich wątków audio.

## Odsłuch muzyków

- Realizator ustawia każdemu węzłowi miks odsłuchowy (wysyłki z 16 ścieżek i szyn efektów,
  stereo). Recorder liczy go i odsyła jednym strumieniem.
- **Muzyk może tylko przyciszać**: z węzła przychodzi prośba „ścieżka 5: −6 dB w moim
  odsłuchu”; recorder mnoży wysyłkę realizatora przez to przyciszenie (≤ 0 dB). Nie kosztuje to
  pasma, a realizator widzi przyciszenia u siebie.
- Swój instrument muzyk słyszy lokalnie (bez sieci): direct monitor interfejsu albo programowo
  w węźle. Węzeł ma dwa suwaki: „miks” (to, co przyszło) i „ja” (lokalny sygnał).
  Ścieżki muzyka są domyślnie wyłączone z jego miksu z sieci (słyszałby się podwójnie).

## Model czasu

Recorder ma zegar próbek `T` (licznik jego wyjścia). Każdy strumień ma znaczniki czasu w
zegarze nadawcy; odbiornik mapuje je na własny zegar i dopasowuje tempo odtwarzania
(rozjazd kwarców kart - typowo 10-100 ppm).

1. Recorder wysyła węzłowi miks: pakiet z próbką miksu dla chwili `T`.
2. Węzeł odtwarza ją; w swoim zegarze `t` wie, którą próbkę `T` właśnie wypuścił
   (historia odtwarzania).
3. Muzyk gra do tego, co słyszy. Węzeł, wysyłając wejście z chwili `t`, dopisuje do pakietu
   `heard` = `T` słyszane wtedy przez muzyka - czyli odtwarzane `L` próbek wcześniej
   (`L` = opóźnienie wejście+wyjście węzła, z kalibracji jak w looperze).
4. Recorder kładzie nagranie w `heard`: dokładnie tam, gdzie muzyk grał na osi czasu.

Opóźnienie sieci i buforów nie wpływa na wyrównanie nagrania, tylko na wygodę grania.
Strumień bez odsłuchu z recordera (`heard` nieznane) jest wyrównywany przez mapowanie zegara
nadawcy na zegar recordera (jak zwykłe wejście na żywo).

## Mikser

- Ścieżka: wzmocnienie wejściowe, faza, bramka szumów z ustawianym progiem (konieczna:
  wycisza szum i przesłuchy mikrofonu między frazami; tylko w miksie i odsłuchach, nagranie
  zostaje suche), kompresor (próg i stosunek), korektor (10 pasm graficznych - oktawy ISO 31 Hz-16 kHz,
  oraz 4 pasma parametryczne z filtrem górno- i dolnoprzepustowym), wstawki efektów,
  suwak, panorama, mute/solo, wskaźniki. Wysyłki po suwaku na szyny efektów i do odsłuchów.
- Szyny efektów (pogłos, echo) i miks główny z korektorem i limiterem. Powroty efektów
  (suwak, wyciszenie; solo ich nie wycisza) idą do sumy i do miksów odsłuchowych.
  Miks główny i odsłuchy mają osobne efekty: solo realizatora zmienia tylko jego pogłos.
- Efekty (`crates/dsp`, wspólne z looperem): echo/delay (też ping-pong), kompresor,
  bramka, pogłos; planowane (5d): chorus, flanger, phaser, tremolo, overdrive.

## Magnetofon i oś czasu

- **Transport**: stop, odtwarzanie, nagrywanie, przewijanie (`Command::Play`, `Record`,
  `Stop`, `Locate`). Odsłuch jak w magnetofonie (auto-input): przy odtwarzaniu ścieżki
  grają swoje nagrania, wejście na żywo słychać w stopie i na nagrywanych ścieżkach.
- **Odtwarzanie**: `engine::Reader` w osobnym wątku czyta pliki WAV i podaje je kolejkami
  `rtrb` (2 s na ścieżkę); wątek audio nie dotyka dysku. Przewinięcie to uzgadnianie
  z numerem generacji, więc nigdy nie zagrają stare próbki; start po 0,25 s zapasu.
- **Nagranie ścieżki dla silnika** (`engine::Clip`): lista odcinków plików (`Segment`:
  plik, położenie jego pierwszej ramki - może być przed 0:00 - i zakres, w którym gra).
  `Clip::overlay` kładzie odcinek na wierzch i wycina to, co pod nim; na styku odcinków
  przejście równej mocy przez 256 próbek (`CROSSFADE`), z użyciem dźwięku pliku za
  granicą.
- **Oś czasu w sesji** (`session.json`): `lanes` - na ścieżkę lista bloków `Region`
  (podejście, położenie pierwszej ramki pliku, opcjonalny zakres `trim`, opcjonalna
  ścieżka pliku `source` dla bloku wklejonego na inną ścieżkę), od dołu; nowszy przykrywa
  starszy. Edycja zmienia tylko bloki - pliki `take-NNN/track-NN.wav` zostają nietknięte,
  więc wszystko da się cofnąć (np. przeciągając krawędź z powrotem albo wstawiając
  podejście jeszcze raz). Kolejne kawałki tego samego nagrania (podzielony blok) idą
  do silnika jako jeden odcinek, bez przejścia. `labels`: etykiety (ścieżka, położenie,
  tekst), niezależne od bloków. `copy_of`: ścieżki będące kopią innej (numer oryginału);
  kopia leży na ścieżce bez wejścia, jej bloki wskazują pliki oryginału (`source`).
  `names`: własne nazwy ścieżek (przed nazwą wejścia albo muzyka). `punch`: zakres wstawki. Starsze pliki sesji (`clips`)
  zamieniają się w bloki przy otwarciu.
- **Wstawka** (punch-in): nagrywanie rusza 2 s przed zakresem i kończy 0,5 s po nim;
  powstaje blok z zakresem `trim` na wierzchu, a plik ma zapas na przejścia.
- **Widok** (`recorder/src/gui/timeline.rs`): fala ze szczytów co 32 próbki
  (`engine::read_peaks`, czytane w tle), powiększenie do 4 ramek na piksel. Zmiana osi
  w trakcie odtwarzania przeładowuje nagrania i gra dalej od tego samego miejsca.
- **Siatka taktów**: liczona z tempa sesji (`TempoSetting`: `bar_beat`, `nearest_bar`,
  `grid_step`), takt 1 w ramce 0, jak w pakiecie Tempo. `grid` w sesji: `show` (domyślnie
  tak) i `snap` (domyślnie nie; przewijanie, wstawka i zaznaczenie do najbliższego taktu).

## Projekty

Projekt to katalog sesji (`session.json`, `take-NNN/`). `recorder/src/project.rs`
pamięta ostatni i ostatnio otwierane projekty w `~/.config/recorder/config.json` (albo
`$XDG_CONFIG_HOME`). Bez parametru program otwiera ostatni projekt, a gdy go nie ma -
okno nowego projektu (wybór katalogu przez portal pulpitu, biblioteka `rfd`). Zmiana
projektu w trakcie pracy zapisuje sesję, zatrzymuje silnik i zastępuje proces nowym
(`exec`) z wybranym katalogiem: każdy projekt może mieć inne wejścia i porty sieciowe,
a okno egui (winit) nie może wystartować drugi raz w tym samym procesie.

## Crate'y

| Crate | Rola | Stan |
|---|---|---|
| `crates/netaudio` | protokół: pakiety, nadajnik, odbiornik z buforem i dopasowaniem zegara, historia odtwarzania; bez JACK | etap 4 |
| `crates/lanbridge` | mostek JACK ↔ sieć: dowolny program jako węzeł | etap 4 |
| `crates/dsp` | korektor, limiter, rampy, bramka, kompresor, echo, pogłos (`fundsp`), efekty gitarowe (przestery z nadpróbkowaniem, wah, chorus, flanger, łańcuch `Pedalboard`), klocki syntezatora (`synth`); bez JACK | etap 5, 9, 10 |
| `crates/engine` | ścieżki, nagrywanie, odtwarzanie (czytnik), wstawki, mikser, efekty, odsłuchy, transport; bez JACK, testy offline | etap 7 |
| `crates/recorder` | aplikacja: JACK, odbiorniki sieciowe, sesje, okno (egui): projekty, transport, wstawka, konsola, korektor, efekty, oś czasu z edycją, etykietami, kopiami i nazwami ścieżek | etap 7 |

## Etapy

1. **Protokół i mostek**: specyfikacja, `netaudio`, `lanbridge`; pomiary opóźnienia i
   rozjazdu zegarów w pętli zwrotnej, testy z symulowaną siecią (straty, wahania, dryf).
   ✅ Pakiety (f32/s24, podział na grupy kanałów), odbiornik z interpolacją sinc i
   regulatorem zegara, historia odtwarzania (`heard`), ping/RTT, mostek JACK.
   ✅ Sprawdzone na PipeWire w pętli lokalnej (kwanty 64-1024, zmiana kwantu w trakcie):
   bufor dobierany sam z bloków obu stron (protokół v2), czysty start, wątki sieciowe
   z priorytetem czasu rzeczywistego (60 s bez braków przy kwancie 128), ukrywanie strat
   (powtarzanie okresu, wyciszanie, przejście krzyżowe - bez trzasków).
   Do zrobienia: pomiary na prawdziwym sprzęcie w LAN.
2. Silnik recordera: 16 ścieżek z sieci i wejść lokalnych, nagrywanie z wyrównaniem czasu,
   zapis na dysk, sesje. Decyzje: nagrania jako WAV float32, jeden plik na ścieżkę i podejście
   (od razu czytelne w DAW); sterowanie z terminala klawiszami do czasu GUI; strumień z sieci
   trafia na ścieżki według portu, na który przychodzi (mapowanie w pliku sesji).
   - 2a. `engine`: ścieżki (źródło = numer wejścia), transport (stop/nagrywanie), wskaźniki
     szczytowe, miks odsłuchowy (suma), nagrywanie uzbrojonych ścieżek z kompensacją
     opóźnienia wejścia (ramka złapana w chwili `t` należy do `t − L`), wątek zapisu WAV
     (kolejki `rtrb`, nagłówek odświeżany co sekundę, żeby awaria nie psuła pliku).
     Polecenia i stan przez kolejki i atomiki; testy offline.
   - 2b. `recorder`: klient JACK, odbiorniki `netaudio` na portach z sesji (wejścia
     sieciowe = wyjścia odbiorników po dopasowaniu zegara, wyrównane jak wejście na żywo;
     wyrównanie po `heard` - etap 4), sesja (katalog z `session.json` i podejściami),
     interfejs w terminalu: uzbrajanie, nagrywanie, wskaźniki.
   ✅ 2a i 2b: sprawdzone w pętli lokalnej (ton przez `lanbridge` → port 9501 → ścieżka 3:
   plik WAV bez luk i przesunięcia na starcie).
   Do zrobienia: nagranie kilku węzłów naraz w LAN.
3. Mikser z korektorem, GUI. Decyzje: interfejs tylko okienkowy (egui, jak w looperze) -
   zastępuje terminalowy; ekran to konsola 16 pasków (suwak, panorama, mute/solo, wskaźnik)
   i panel korektora wybranej ścieżki z wykresem charakterystyki.
   - 3a. `dsp`: filtry biquad (RBJ), korektor ścieżki (filtr górnoprzepustowy, 10 pasm
     graficznych, 4 parametryczne, dolnoprzepustowy) z płynną zmianą nastaw i wykresem
     charakterystyki, rampy wzmocnienia, panorama, limiter z wyprzedzeniem, bramka (z loopera).
     ✅ 16 pełnych korektorów to ok. 6% jednego rdzenia (ThinkPad X270). Looper może
     przejść na `dsp::gate` (API bez zmian poza `db_to_level` → `dsp::db_to_gain`).
   - 3b. `engine`: pasek kanałowy (wzmocnienie wejściowe, faza, korektor, suwak, panorama,
     mute/solo), szyna główna (korektor, suwak, limiter), wskaźniki po suwaku; miks zapisany
     w sesji.
     ✅ Nagranie pozostaje suche (przed miksem); limiter zawsze chroni wyjścia (−1 dBFS,
     wyprzedzenie 1,5 ms = opóźnienie odsłuchu); pary stereo z sieci domyślnie rozłożone
     w panoramie na lewo i prawo; ustawienia w `session.json` (`mix`, `master`).
   - 3c. `recorder`: GUI - transport, uzbrajanie, konsola, panel korektora, stan sieci.
     ✅ Okno egui zastąpiło terminal; miks zapisuje się w sesji 2 s po ostatniej zmianie
     i przy zamknięciu; zamknięcie w trakcie nagrywania najpierw kończy podejście.
4. Miksy odsłuchowe do muzyków, przyciszenia, suwaki „miks”/„ja” w mostku. Decyzje: miks
   odsłuchowy muzyka to od razu miks główny bez jego ścieżek, a realizator koryguje
   wysyłki tylko tam, gdzie trzeba; muzyk steruje odsłuchem w oknie lanbridge (egui,
   `--no-gui` bez ekranu); nagrania z sieci wyrównane po `heard`.
   - 4a. Odsyłanie miksu: `engine` liczy do 8 miksów odsłuchowych (wysyłki po suwaku
     i panoramie, wyciszenie działa, solo nie; limiter na każdym), recorder odsyła miks na
     adres, z którego węzeł nadaje (`netaudio::Peer`), i wyrównuje nagranie po `heard`.
     ✅ Pętla lokalna (szum ograniczony pasmem przez lanbridge i z powrotem): nagranie
     węzła pokrywa się z nagraniem źródła z dokładnością ±15 próbek (0,3 ms) przy kwancie
     256-1024; resztę daje wahanie bufora odbioru w trakcie podejścia. Bez `heard` byłoby
     to całe opóźnienie w obie strony (kilka tysięcy próbek).
   - 4b. Sterowanie (protokół v3): węzeł przedstawia się nazwą i wysyła przyciszenia,
     recorder - nazwy ścieżek i które są węzła.
     ✅ Komunikaty Hello/Tracks na UDP w tym samym gnieździe co dźwięk (zamiast osobnego
     TCP: bez dodatkowych portów i konfiguracji, stan wysyłany w całości co sekundę);
     recorder mnoży wysyłki do miksu węzła przez jego przyciszenia i pokazuje jego nazwę.
   - 4c. Okno lanbridge (suwaki „miks” i „ja”, przyciszenia ścieżek), widok „odsłuch:
     muzyk” w konsoli recordera, ustawienia miksów odsłuchowych w sesji.
     ✅ Oba okna sprawdzone w pętli lokalnej: przyciszenia z mostka trafiają do recordera,
     a ten pokazuje nazwy i własne ścieżki węzła. Wysyłki zmienione przez realizatora
     zapisują się w `session.json` (`monitors`, tylko różnice względem domyślnych). Nazwa
     węzła domyślnie z nazwy komputera; bez ekranu `--no-gui` (dawny wydruk w terminalu).
5. Biblioteka efektów (od razu dostępna w looperze).
   - 5a. Bramka szumów na każdej ścieżce (konieczna): `dsp::Gate` po wzmocnieniu
     wejściowym, przed korektorem; w pasku włącznik i próg w dB, wskaźnik otwarcia bramki;
     ustawienia w sesji. Nagranie pozostaje suche.
     ✅ Gotowa bramka z loopera (histereza 6 dB, podtrzymanie 150 ms, wygaszanie 80 ms);
     próg liczony po wzmocnieniu wejściowym; sprawdzona w oknie na szumie.
   Decyzje: najpierw szyny efektów, potem kompresor (próg i stosunek, reszta dobierana
   sama), na końcu wstawki; pogłos z `fundsp`.
   - 5b. Szyny efektów: pogłos (`fundsp`, sieć FDN; ustawienia: wielkość sali, czas,
     tłumienie) i echo (własne: czas z płynną zmianą, powtórzenia, barwa, ping-pong).
     Wysyłki z pasków po suwaku i panoramie, powroty do sumy i odsłuchów.
     `fundsp` ustala parametry pogłosu przy budowie i przy tym alokuje, więc zmiana to
     nowy pogłos zbudowany w wątku okna (`Control::set_effects`), przekazany kolejką
     `rtrb`; stary wybrzmiewa 0,3 s i wraca drugą kolejką do zwolnienia poza wątkiem audio.
     Koszt (pełna optymalizacja): pogłos 1,3 % rdzenia, echo 0,14 %; drugi komplet
     efektów działa tylko przy miksach odsłuchowych.
     ✅ Sprawdzone w oknie na szumie (wysyłki P/E w paskach, powroty obok mastera, panel
     ustawień); testy: czas i sprzężenie echa, ping-pong, zanik pogłosu, wymiana pogłosu
     bez alokacji, wysyłki i powroty w sumie i odsłuchach, solo.
   - 5c. Kompresor na każdej ścieżce: próg i stosunek, wskaźnik ściszenia; atak,
     zwolnienie i wyrównanie głośności dobierane automatycznie.
     ✅ `dsp::Compressor`: detekcja poziomu w dB co próbkę, miękkie kolano 6 dB, atak
     10 ms, zwolnienie 150 ms, wyrównanie = połowa ściszenia sygnału 0 dBFS. W pasku po
     bramce, przed korektorem; przycisk C, próg, stosunek i pasek ściszenia. Nagranie
     pozostaje suche.
   - 5d. Wstawki (`dsp`, od razu dla loopera): chorus, flanger, phaser, tremolo, overdrive.
6. Integracja z looperem (tempo i transport z recordera, pętle na osobnych ścieżkach).
7. Magnetofon w pełni: odtwarzanie i dogrywanie, punch-in, eksport, bezstratne
   uzupełnianie nagrań (NACK). Decyzje: jedna oś czasu („jak magnetofon”); nagrania ścieżki
   to bloki na osi (od 7c; wcześniej jedno bieżące nagranie), starsze podejścia zostają
   na dysku i można je wstawić z powrotem; odsłuch automatyczny jak w magnetofonie (auto-input) - przy odtwarzaniu
   ścieżka z nagraniem gra je (także uzbrojona), nagrywaną ścieżkę słychać na żywo,
   w stopie wszystko na żywo. (Pierwsza wersja dawała uzbrojonym ścieżkom wejście już
   przy odtwarzaniu - w próbie wyglądało to, jakby odtwarzanie nie działało.)
   - 7a. Odtwarzanie i dogrywanie: `engine::Reader` (osobny wątek) czyta pliki WAV
     bieżących nagrań i podaje je kolejkami `rtrb` (2 s na ścieżkę); przewinięcie to
     uzgadnianie z numerem generacji (wątek audio opróżnia kolejki, czytnik wypełnia od
     nowej pozycji, start po 0,25 s zapasu). Nagrywanie podczas odtwarzania zaczyna nowe
     podejście w bieżącej pozycji (`Take.start` w sesji); numeracja podejść ciągnie się
     przez kolejne uruchomienia.
     ✅ Testy: odtwarzanie co do próbki (też po przewinięciu), dogrywanie od miejsca
     startu, numeracja. W pętli lokalnej przez `lanbridge` dograne nagranie pokrywa się
     ze źródłem z dokładnością do 42 próbek (< 1 ms, korelacja 0,997); odchyłka powoli
     rośnie w trakcie podejścia, bo regulatory buforów odbioru po obu stronach dociągają
     wypełnienie do celu, a kompensacja jest mierzona na starcie.
   - 7b. Punch-in/out (wstawka): nagrywanie fragmentu w zaznaczonym zakresie.
     Nagrywanie rusza 2 s przed zakresem i zatrzymuje się 0,5 s po nim; plik podejścia
     obejmuje całość (zapas na przejścia), a w sesji podejście pamięta zakres i nagranie,
     na które je nałożono (`Take.punch`). Nagranie ścieżki to warstwy: `engine::Clip`
     jest listą odcinków plików, a `Clip::overlay` wycina pod wstawką; na granicach
     przejście równej mocy przez 256 próbek. Nagrywana ścieżka słyszy w zakresie wejście,
     poza nim swoje nagranie (z tymi samymi przejściami), więc odsłuch brzmi jak wynik.
     Usunięcie bloku wstawki z osi cofa ją.
     ✅ Testy: składanie warstw, zachowanie mocy w przejściach, odtwarzanie wstawki
     z przejściami i odsłuch wokół zakresu co do próbki; w oknie: zapis wstawki,
     samoczynny stop, pasek zakresu na osi czasu.
   - 7c. Oś czasu z blokami i wstępna edycja (szczegóły: „Magnetofon i oś czasu”).
     Decyzje: wiersz na ścieżkę, każde nagrywanie dodaje bloki na nagrywanych
     ścieżkach; przeciąganie przesuwa pojedynczy blok, z Shift całe podejście; edycja
     niedestrukcyjna (pliki nagrań zostają nietknięte).
     - Bloki, przesuwanie, usuwanie z osi i wstawianie podejść z powrotem; przebiegi fali.
     - Kopiowanie, wklejanie (także na inną ścieżkę) i powielanie bloków (Ctrl+C/V/D).
     - Podział (S), przycinanie krawędzi, zaznaczanie fragmentu na ścieżkach: przytnij,
       wytnij, kopiuj, podziel na granicach, ustaw jako zakres wstawki.
     - Powiększanie do milisekund, wysokość wierszy.
     - Etykiety tekstowe w miejscu ścieżki.
     - Projekty: ostatni otwierany sam, okno nowego projektu, zmiana projektu z menu.
     - Własne nazwy ścieżek (także w liście ścieżek wysyłanej muzykom).
     - Kopia ścieżki na wolną ścieżkę bez wejścia (bloki, etykiety, ustawienia paska
       i wysyłki odsłuchów); kopia tylko do edycji, bez nagrywania.
     - „Wyczyść…”: sesja od nowa, nagrania do kosza (`gio trash`), numeracja od 1.
     ✅ Testy: bloki obok siebie i na wierzchu, przesunięcie (też poza początek pliku),
     kopiowanie i wklejanie na inną ścieżkę, podział bez przejścia, wycinanie
     i przycinanie zakresu na kilku ścieżkach, krawędzie w granicach nagrania, zamiana
     starego formatu sesji, etykiety, kopia ścieżki i jej usunięcie, nazwy ścieżek,
     pamięć ostatnich projektów, nazwa i miejsce nowego projektu; w oknie: operacje
     i zrzuty widoku wywołane skryptem, także start bez projektu i zmiana projektu
     (bez systemowego okna wyboru katalogu).
   - 7d. Eksport miksu do pliku.
   - 7e. NACK: bezstratne uzupełnianie nagrań z sieci.
8. Program dla muzyka `acompanion` (osobne repozytorium, `netaudio` z gita): bez wiersza
   poleceń, sam znajduje recorder, poziom własnego mikrofonu, suwaki „miks” i „ja”,
   1 albo 2 kanały, lampka nagrywania i zegar. Po stronie recordera (protokół w wersji 4):
   ogłoszenia wejść (Announce) i stan transportu (Transport); strumień z mniejszą liczbą
   kanałów niż wejście (sam mikrofon) zostawia pozostałe ścieżki ciche.
   ✅ Recorder rozgłasza projekt i wejścia (sprawdzone odbiorem w sieci); kodowanie
   i dekodowanie nowych wiadomości w testach. Ogłoszenia i transport przeniesione
   z pętli okna do osobnego wątku (przy ukrytym oknie drugi komputer nie widział recordera).
   ✅ Sprawdzone w sieci lokalnej: acompanion na drugim komputerze sam znalazł recorder.
9. Program dla gitarzysty `gcompanion` (osobne repozytorium): to samo co acompanion
   (jeden kanał) plus łańcuch efektów z `dsp::Pedalboard`: wah (pozycja z pedału MIDI;
   program sam przyjmuje pierwszy poruszony kontroler), fuzz oktawowy, fuzz, boost,
   overdrive, distortion, chorus, flanger, delay; kolejność i włączenie każdego efektu
   wybiera gitarzysta, przełączanie bez trzasków. Przestery liczone przy 4× częstotliwości
   próbkowania (filtry Butterwortha 8. rzędu), żeby harmoniczne nie zawijały się w pasmo.
10. Syntezator analogowy `kcompanion` (osobne repozytorium): węzeł jak acompanion,
    sterowany z klawiatury MIDI, polifoniczny. Głos: 3 VCO, suboscylator, szum, mikser,
    VCF, VCA, dwa ADSR, LFO; za sumą głosów korektor i efekty z `dsp`.
    - 10a. Klocki w `dsp::synth` (wspólne, bez JACK), liczone próbka po próbce, żeby
      każda modulacja mogła się zmieniać co próbkę:
      `Oscillator` (sinus, trójkąt, piła, prostokąt ze zmienną szerokością; hard sync,
      FM przez częstotliwość podawaną co próbkę; ograniczenie pasma metodą PolyBLEP/PolyBLAMP,
      wyjście opóźnione o próbkę, więc także skoki synchronizacji są wygładzane z obu stron),
      `SubOscillator` (prostokąt 1 lub 2 oktawy niżej, przełączany cyklami VCO),
      `Noise` (biały, różowy), `Drift` (powolne błądzenie stroju jak w analogu),
      `Ladder` (drabinka 24/12 dB/okt. w postaci ZDF z nasyceniem `tanh` na wejściu,
      samowzbudzenie przy pełnym rezonansie, połowa utraty basu wyrównana), `Svf`
      (12 dB/okt.: dolno-, pasmowo-, górnoprzepustowy, zaporowy; Q do 20), `Envelope`
      (ADSR o krzywych ładowania kondensatora, atak od bieżącego poziomu, szybkie
      wygaszenie dla kradzieży głosu), `Lfo` (sinus, trójkąt, piły, prostokąt, S&H,
      gładki losowy; opóźnione wejście), `note_to_hz`.
      ✅ Testy: wysokość i poziomy przebiegów, aliasy piły −39 dB względem podstawowej
      przy 2,3 kHz (naiwna piła −23 dB), trójkąt −66 dB; synchronizacja i suboscylator,
      widmo szumu białego i różowego, nachylenia i rezonans filtrów, samowzbudzenie
      drabinki na częstotliwości odcięcia, czasy obwiedni, kształty i okres LFO, odporność
      na NaN i skrajne wartości, wszystko w `assert_no_alloc`. Koszt pełnego głosu
      (3 VCO, sub, szum, drabinka, 2 ADSR, LFO, dryf) ok. 0,6 % rdzenia (profil dev).
    - 10b. Głos monofoniczny z MIDI i JACK (repozytorium kcompanion): biblioteka bez JACK
      (dekodowanie MIDI, `Patch` z zakresami i zapisem JSON, `Voice`: 3 VCO z sync
      VCO2→VCO1 i FM VCO1 przez VCO3, sub, szum, mikser, drabinka albo SVF z odcięciem
      sterowanym obwiednią, klawiaturą, LFO i siłą uderzenia, VCA z ADSR, vibrato z LFO
      i kółka, pitch bend, portamento, dryf; `Synth`: ostatni klawisz wygrywa, legato
      wraca do trzymanego, sustain, all notes/sound off). `main.rs`: port MIDI i dwa
      wyjścia, renderowanie do chwili każdego zdarzenia (co do próbki), samodzielne
      łączenie ze sprzętem.
      ✅ Testy: wysokość, strój oscylatorów i pitch bend, legato, sustain, siła uderzenia,
      skrajne ustawienia wszystkich filtrów bez wybuchów, zakresy patcha i JSON, MIDI
      z błędnymi bajtami; wszystko w `assert_no_alloc`. Uruchomione z serwerem JACK
      (dummy): porty i połączenia działają.
    - 10c. Polifonia: stała pula 16 głosów (tworzona przy starcie), tryby `PlayMode`:
      poly (liczba głosów z patcha), mono i unison (2-8 głosów na klawiszu, rozstrojenie
      rozłożone równo, poziom 1/√n). Przydział głosu w trybie poly: głos grający już ten
      klawisz, najdłużej cichy, najcichszy wybrzmiewający, najstarszy trzymany pedałem,
      najstarszy trzymany klawiszem; zabrany głos zaczyna atak od bieżącego poziomu
      (bez trzasku). Oscylatory głosów startują w różnych fazach (jak swobodnie biegnące
      analogowe), więc unison nie zaczyna się „flangerem”. Zmiana trybu wycisza wszystko,
      zmniejszenie liczby głosów wygasza nadmiarowe.
      ✅ Testy: akordy, ponowne wciśnięcie tego samego klawisza, kolejność kradzieży,
      sustain w poly, unison z dudnieniem i legato, 16 głosów naraz; w `assert_no_alloc`.
      Uwaga: SVF przy pełnym rezonansie (Q = 20) i wielu źródłach daje bardzo głośny
      sygnał - limiter na wyjściu w 10f.
    - 10d. Okno (egui) i presety. Okno wysyła do wątku audio całe patche i komunikaty
      MIDI z klawiatury ekranowej kolejką `rtrb` (`engine::Remote`), wątek audio odsyła
      stan co okres (głosy, szczyt, licznik MIDI); `Engine::process` to całe ciało
      callbacku JACK. Klawiatura ekranowa: mysz (wysokość na klawiszu = siła) i klawisze
      komputera. Presety fabryczne w kodzie (9 brzmień), własne jako JSON
      w `~/.config/kcompanion/presets/` (zapis przez plik tymczasowy, `serde(default)`,
      więc starsze pliki się wczytują). Ostatni stan w `config.json`, zapisywany 2 s po
      zmianie i przy zamknięciu. `--headless`: bez okna.
      ✅ Testy: silnik (polecenia i zdarzenia MIDI co do próbki, śmieci i zła kolejność
      zdarzeń, w `assert_no_alloc`), magazyn presetów (nazwy, zapis, lista, uszkodzone
      i stare pliki, usuwanie), konfiguracja, wszystkie presety fabryczne grają.
      Okno sprawdzone na Xvfb z serwerem JACK dummy: gra myszą i klawiaturą, wybór,
      zapis i przywracanie presetu, zamknięcie przez menedżer okien.
    - 10e. Węzeł sieciowy, jak gcompanion (wspólne `link.rs` i `discovery.rs`):
      wykrywanie recorderów, dołączenie jednym przyciskiem, wysyłka stereo na dwie
      ścieżki, odsłuch miksu z suwakami „Miks” i „Ja”, lampka transportu z zegarem,
      automatyczne ponowne dołączenie do ostatniej sesji. Callback JACK: silnik pisze
      do bufora „na sucho”, który idzie do sieci i (z miksem) na wyjście. Opóźnienie
      zgłaszane recorderowi (`heard`) to tylko opóźnienie odtwarzania - syntezator
      nie ma toru wejściowego.
      ✅ Test end-to-end na Xvfb z JACK dummy i prawdziwym recorderem: wykrycie,
      dołączenie, sygnał na ścieżkach 3-4 konsoli, stan NAGRYWANIE w kcompanion,
      nagrane `take-001/track-03.wav` i `track-04.wav` z dźwiękiem.
    - 10f. Efekty i limiter. Łańcuch za głosami (`kcompanion::fx`): korektor
      trzypasmowy (`dsp::Eq`) na mono, `dsp::StereoChorus` (nowy: dwie kopie przemiatane
      w przeciwnych kierunkach, mono → stereo), echo i pogłos jako wysyłki (płynnie
      ściszane wejście, ogon wybrzmiewa, efekt cichy i wyłączony nie jest liczony),
      na końcu `dsp::Limiter` z sufitem −1 dBFS. Efekty są częścią patcha (presety
      fabryczne je mają, stare pliki wczytują się z efektami wyłączonymi). Pogłos przy
      zmianie gałek budowany jest w wątku okna (`engine::Remote`, nie częściej niż co
      100 ms) i przekazywany kolejką; zużyte jednostki wracają drugą kolejką. Silnik
      i sieć są teraz stereo (recorder z jednym kanałem dostaje lewy).
      ✅ Testy: bez efektów wyjście = sygnał głosów (opóźniony o look-ahead), limiter
      przy 4-krotnym przesterowaniu, chorus (szerokość, wyłączanie bez trzasku), echo
      (powtórzenia, wybrzmiewanie po wyłączeniu), wymiana pogłosu przez kolejki,
      wszystkie presety fabryczne z efektami poniżej sufitu; w `assert_no_alloc`.
    - 10g. MIDI learn i LFO w tempie. Tabela `learn::Param` (makro: nazwa, zakres,
      skala liniowa/logarytmiczna, pole patcha) opisuje każdą płynną gałkę; okno rysuje
      z niej suwaki, a wartość CC 0-127 przebiega cały zakres jak suwak. Wątek audio
      przekazuje oknu każdą zmianę CC kolejką `rtrb`; okno przypisuje (uczenie) albo
      zmienia patch i odsyła go jak przy ruchu myszą. Mapa CC → gałka jest w konfiguracji
      (należy do klawiatury), nieznane wpisy z innych wersji są pomijane. LFO: pole
      `lfo_sync` (4 takty … 1/32, triole, 1/8 z kropką) zamiast tempa w Hz. Tempo:
      ustawione w oknie albo z zegara MIDI (średni odstęp 24 ostatnich taktów zegara,
      więc nowe tempo jest właściwe po jednej ćwierćnucie; po 0,5 s bez zegara wraca
      ustawione). Zmiana tempa nie przestawia fazy LFO.
      ✅ Testy: każda gałka przebiega swój zakres w granicach patcha, mapa (jedna gałka -
      jeden CC, wczytywanie z nieznanymi wpisami), LFO za tempem bez alokacji, zegar MIDI
      140 BPM z zakłóceniami i powrót do tempa okna. W oknie na Xvfb ze źródłem MIDI
      w JACK: uczenie CC74 → odcięcie, przypisanie po restarcie, synchro 1/8 przy 120
      i przy zegarze 133 BPM.
    - 10h. Tempo sesji w protokole. Recorder: tempo i metrum w sesji (`session.json`,
      starsze sesje dostają 120 BPM 4/4), pole „BPM” i „metrum” obok zegara; wątek
      ogłoszeń wysyła muzykom pakiet Tempo (`kind` 9) razem z Transport i od razu po
      zmianie. Nowy rodzaj pakietu zamiast zmiany Transport: starsze węzły go pomijają,
      więc wersja protokołu zostaje 4 (`docs/PROTOCOL.md`). Pakiet ma też początek siatki
      taktów na osi czasu (na razie 0) - dla loopera. kcompanion: tempo sesji ma
      pierwszeństwo przed zegarem MIDI i tempem z okna, dopóki przychodzi (3 s); pole
      tempa przeniesione do paska sieci obok lampki transportu.
      ✅ Testy: kodowanie i walidacja pakietu, wysyłka tempa z transportem i od razu po
      zmianie, stare sesje; w kcompanion kolejność źródeł tempa. Na Xvfb z prawdziwym
      recorderem: zmiana 120 → 90 BPM w recorderze widoczna w kcompanion („Tempo sesji”),
      po rozłączeniu wraca tempo z okna.
      `link.rs` z polem `tempo` przeniesiony też do acompanion i gcompanion (na razie
      tylko odbiór); looper może brać z pakietu tempo i siatkę taktów.
11. Automat perkusyjny `pcompanion` (osobne repozytorium, `dsp` i `netaudio` ze ścieżki
    `../recorder/crates/...` jak kcompanion): węzeł jak kcompanion, grający w tempie
    i w takt osi czasu recordera. Decyzje: dźwięki wbudowane (syntezowane w programie,
    działają od pierwszego uruchomienia, bez kłopotów z licencją) i zestawy sampli WAV
    (katalog z plikiem opisu: instrumenty, autor, licencja); tempo i start/stop
    z recordera (bez recordera własne tempo i transport); pady AKAI LPD8 do grania na
    żywo i dogrywania do wzorca.
    - 11a. Synchronizacja co do próbki: pakiet Sync (`kind` 10) zaraz po Transport -
      pozycja osi czasu i ramka zegara miksu odsłuchowego, w której ten miks ją niesie
      (z opóźnieniem limitera wyjść). Recorder: `Engine::set_stream_clock` przed każdym
      blokiem, `Status::sync_offset`. Węzeł: pozycja osi w bloku = `position` +
      (ramka miksu grana w tym bloku według historii odtwarzania − `clock`), a jego
      strumień ma `heard` z tej samej historii, więc krok wzorca ląduje w nagraniu
      dokładnie w swoim miejscu osi. Starsze węzły pomijają nowy pakiet.
      ✅ Testy: kodowanie pakietu; w silniku materiał z pozycji `p` wychodzi w ramce
      `p + offset` (z opóźnieniem limitera); wysyłka Sync razem z Transport.
    - 11b. Biblioteka (bez JACK, testy offline): zestaw 16 instrumentów (wbudowany
      syntezowany i z plików WAV, przeliczanych na częstotliwość próbkowania programu),
      odtwarzanie z głośnością, panoramą, strojem, skróceniem wybrzmiewania i grupami
      wyciszania (hi-hat zamknięty ucina otwarty); wzorce 16 instrumentów × do 64
      kroków z dynamiką kroków, akcentem i swingiem; sekwencer liczący kroki co do
      próbki od początku siatki taktów; efekty z `dsp` (pogłos, kompresor, limiter).
      ✅ Wbudowany zestaw 16 instrumentów syntezowanych z `dsp::synth` (stopa i tomy:
      sinus z opadającą wysokością; werbel, klaśnięcie, shaker: szum przez `Svf`;
      hi-haty, talerze, tamburyn: sześć prostokątów jak w analogowych automatach);
      zestawy WAV z `kit.json` albo rozpoznawane po nazwach plików, przeliczane przez
      `rubato`. Sekwencer w ćwierćnutach: z recorderem pozycja z osi czasu, sam -
      własny licznik; kroki co do próbki, spóźnione po starcie lub skoku do 30 ms
      jeszcze grają, skok > 10 ms ustawia sekwencer od nowa (wzorce ułożone od początku
      siatki). Kolejny wzorzec startuje po końcu bieżącego. Limiter opóźnia wyjście,
      więc z recorderem sekwencer gra o tyle do przodu. Kompresor - później.
      ✅ Testy: kroki co do próbki sam i na osi czasu recordera (start w połowie taktu,
      stop), swing, skok na osi bez grania kroków pomiędzy, dogrywanie z padów
      (wyrównanie do kroku, bez podwójnego uderzenia), kolejka wzorców, ucinanie
      hi-hatu, wyciszenie i solo, strój i wybrzmienie, zestawy WAV i `kit.json`, zapis
      ustawień; wszystko w `assert_no_alloc`. `cargo run --example render` nagrywa
      wzorce do WAV bez JACK.
    - 11c. Węzeł JACK: `midi_in`, `out_l`/`out_r`, sieć jak w kcompanion (kopie
      `link.rs`, `discovery.rs`, pasek sieci), stereo do recordera.
      ✅ Callback: najpierw miks z sieci, z historii odtwarzania i Sync pozycja osi,
      potem silnik; `heard` strumienia bez opóźnienia (perkusja i miks wychodzą
      razem). Porty i połączenia sprawdzone w trybie `--headless`.
      Do zrobienia: próba z recorderem w sieci (czy nagrana perkusja leży na taktach).
    - 11d. Okno: siatka kroków, wzorce A-H, tempo, swing, ustawienia instrumentów,
      wybór zestawu; granie i dogrywanie z LPD8 (pady 36-43, kanał 1 = instrumenty 1-8,
      kanał 2 = 9-16) i z klawiatury komputera.
      ✅ Okno: przyciski Start/„Graj z recorderem”, Dogrywaj, pozycja takt.ćwierćnuta,
      tempo (sesji albo własne), wzorce A-H (kolejka, Shift - od razu, kopiuj/wyczyść),
      długość 8-64, podział 1/16, triola, 1/8, swing; siatka z akcentami i malowaniem
      przeciąganiem, M/S; panel instrumentu, wybór zestawu z licencją, pogłos, limiter,
      ustawienia padów i podpowiedź nieprzypisanej nuty; ikona.
      Do zrobienia: sprawdzenie okna na ekranie i z LPD8.
    - 11e. Tryb piosenki (kolejka wzorców), więcej wyjść (instrumenty na osobne ścieżki
      recordera).
