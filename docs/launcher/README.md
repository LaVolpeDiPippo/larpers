# LARP Launcher (anteprima)

Il launcher è un'applicazione Windows nativa in Rust/egui. I BAT e lo script
PowerShell esistenti restano nel repository e non vengono modificati.

## Build

Dalla radice del repository:

    cargo build --release -p larp-launcher

Il binario risultante è:

    target/release/larp-launcher.exe

Per mostrare il piano di avvio senza lanciare il gioco:

    target/release/larp-launcher.exe --dry-run

Per aprire la GUI senza caricare le mod nella sessione corrente:

    target/release/larp-launcher.exe --safe

## Funzioni

- rilevamento dei percorsi di LARP e del file game-dir.txt;
- selezione di larp.exe e della cartella del gioco;
- percorsi modificabili per cache shader, cache pipeline, dati/salvataggi e
  cartella mod dedicata;
- profilo Series S / Series X, input Automatico / Mouse e tastiera / Controller;
- DirectStorage Weighted / FIFO;
- avvio diretto di larp.exe con log separato;
- scelta della risoluzione tra quelle realmente presenti nel catalogo LARP;
- modifica conservativa di settings.ini, con backup e rispetto del valore F10;
- catalogo community online (PortWatch mods.json + tracker), installazione di
  pacchetti dalle release GitHub e importazione di archivi ZIP locali;
- installazione in una sottocartella dedicata per pacchetto, con manifesto,
  verifica SHA-256 quando pubblicata dalla release, controllo dei nomi DLL/ASI,
  attivazione/disattivazione dell'intero pacchetto e rimozione;
- elenco dei file DLL/ASI, ordine effettivo, duplicati e interruttori per file;
- precompilazione offline delle pipeline registrate, con limite di thread
  configurabile e log/progresso;
- profiling GPU opzionale tramite LARP_CARD_TIMES.

## Mod, sicurezza e tasti

Il catalogo è un indice di repository GitHub e non garantisce che ogni mod sia
compatibile con ogni build del gioco. Il launcher installa i file distribuiti
nelle release GitHub; non compila automaticamente il codice sorgente di un
repository. Se una mod non pubblica una release con DLL/ASI o un archivio ZIP
installabile, va fornito il pacchetto ZIP già compilato.

Gli ZIP sono trattati come input non attendibile: il launcher rifiuta traversal
di percorso, link simbolici, eseguibili e script, DLL di sistema/proxy,
archivi e file oltre i limiti impostati. Un digest SHA-256 pubblicato viene
verificato; un pacchetto senza digest o uno ZIP locale richiede consenso
esplicito. Le DLL/ASI sono comunque codice nativo: installa soltanto mod di cui
ti fidi.

Le cartelle separate evitano collisioni di file tra pacchetti; l'installazione
rifiuta nomi DLL/ASI già usati e il toggle di un pacchetto ricontrolla le
collisioni. Questo non può risolvere automaticamente conflitti di hotkey
definiti dentro DLL/ASI di terze parti: servono impostazioni o metadati forniti
dalla singola mod. Le mod legacy senza manifesto rimangono intatte e sono
mostrate nell'elenco file.

## Shader e pipeline

Il comando offline di LARP può riprodurre e compilare le pipeline già registrate
nelle sessioni precedenti senza avviare il gioco. Non può ricavare shader o
pipeline mai osservati: per aumentare la copertura occorre visitare prima le
scene interessate. Esegui la preparazione con il gioco chiuso; può richiedere
tempo, CPU e memoria.

## Controller

- Mouse e tastiera: modalità PC del runtime LARP.
- DualShock 4, DualSense e DualSense Edge: supporto HID nativo USB/Bluetooth;
  non richiedono un driver aggiuntivo per essere letti.
- Xbox/XInput: supporto tramite XInput.
- Altri gamepad: il runtime può usare SDL3. Il launcher può scaricare la
  libreria ufficiale SDL3.dll e verificarne l'hash; è una libreria user-mode,
  non un driver di sistema.

Per dispositivi che richiedono un remapper o un driver specifico, usa il
software ufficiale del produttore o Steam Input. Il launcher non installa
driver kernel di terze parti e sconsiglia di sovrapporre più remapper virtuali.

## Presentazione AMD

L'opzione AMD FSR Frame Generation usa il wrapper swapchain DX12 di AMD
FidelityFX quando il runtime FSR FG compatibile è presente. È sperimentale,
disattivata per impostazione predefinita e non è una sostituzione generica della
swapchain per tutte le GPU AMD: se provider o interfaccia compatibile mancano,
LARP mantiene il proprio percorso di presentazione. Non modifica i profili
driver NVIDIA.

## Limiti noti

Questa è una consegna incrementale, non ancora un sostituto completo dei BAT.
Non include installazione ZIP/7z con dipendenze automatiche, risoluzione
universale delle hotkey, backup/ripristino dei salvataggi, diagnostica completa,
localizzazione completa, prove di accessibilità a DPI elevato o un pacchetto
finale con icona e manifest Windows.