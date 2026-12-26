# LARP Launcher (anteprima)

Il nuovo launcher è un'applicazione Windows nativa in Rust/egui. I BAT e lo
script PowerShell esistenti restano nel repository e non vengono modificati
da questa prima fase.

## Build

Dalla radice del repository:

    cargo build --release -p larp-launcher

Il binario risultante è:

    target/release/larp-launcher.exe

Per mostrare il piano di avvio senza lanciare il gioco:

    target/release/larp-launcher.exe --dry-run

Per aprire la GUI senza caricare le mod nella sessione corrente:

    target/release/larp-launcher.exe --safe

## Funzioni presenti in questa anteprima

- rilevamento dei percorsi di LARP e del file game-dir.txt;
- selezione di larp.exe e della cartella del gioco;
- percorsi modificabili per cache shader, cache pipeline e dati/salvataggi;
- profilo Series S / Series X, input Automatico / Mouse e tastiera / Controller;
- DirectStorage Weighted / FIFO;
- avvio diretto con std::process::Command, stdout e stderr in bin/logs;
- scelta della risoluzione tra quelle realmente presenti nel catalogo LARP;
- modifica conservativa di settings.ini, backup prima della prima modifica e
  sincronizzazione con il valore letto da F10 dopo la sessione;
- elenco mod DLL/ASI, ordine effettivo, duplicati e attivazione tramite .off;
- Profiling GPU opzionale tramite LARP_CARD_TIMES.

La risoluzione è persistita in data/<TitleId>/settings.ini. Il launcher non
imposta LARP_RESOLUTION nell'ambiente del processo: ciò evita di bloccare il
valore impostato dal menu F10. Sono accettate soltanto le sette dimensioni
attualmente dichiarate in crates/larp-game/src/settings.rs.

## Limiti noti

Questa è una prima consegna incrementale, non ancora un sostituto completo dei
BAT. Non include ancora:
- installazione sicura di ZIP/7z o catalogo remoto delle mod;
- manifest, dipendenze e conflitti tra mod;
- backup e ripristino dei salvataggi;
- preload offline e importazione delle opzioni legacy;
- diagnostica avanzata, lettura automatica dei crash e zip guidato;
- localizzazione completa e prove di accessibilità a DPI elevato;
- pacchetto di distribuzione con icona e manifest Windows.

Non comprende alcuna gestione dei profili driver NVIDIA o elevazione
amministrativa. Il profilo driver resta un'operazione manuale e separata.
