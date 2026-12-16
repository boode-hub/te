te - the text editor for huge files
====================================

Run:        double-click te.exe (no installer, no admin rights)
Open:       File > Open, drop a file on the window, or "Open with > te" in Explorer
Update:     Help > Check for updates. Only releases signed with te's key are installed;
            the previous version is kept as te.old.exe until the new one has started.
Settings:   te.cfg next to te.exe (created on first run); saved looks go in profiles\
Tabs:       te reopens with the tabs you left open; new tabs not saved yet are kept in session\.
            Double-click a tab to rename it; Save As offers that name.
Encoding:   UTF-8, UTF-16 and ANSI files are saved back the way they came (Edit > Encoding).
Changes:    a file another program changes reloads by itself, or te asks if you have edits.
Own fonts:  put .ttf / .otf files in a fonts\ folder next to te.exe
Crashes:    if anything goes wrong, details are written to te-crash.log next to te.exe
Uninstall:  delete this folder

"Windows protected your PC"? te isn't code-signed yet: click More info, then Run anyway.

Shortcuts:  Ctrl+O open, Ctrl+S save, Ctrl+F find, Ctrl+H replace, Ctrl+G go to line,
            Ctrl+Shift+F search open tabs or folder, Ctrl+\ split view, Ctrl+, appearance,
            Alt+Z word wrap, Ctrl+L select line, Alt+Up/Down move line,
            Tab/Shift+Tab indent selected lines, Ctrl+Left/Right word by word,
            Ctrl+Backspace delete word. Double-click a word, triple-click a line.
            Right-click the text for Copy, Paste and every tool.

Command line:
  te.exe [file ...]       open files (or a folder)
  te.exe --install-update install the latest signed release without a window
  te.exe --version        print the version

Home:       https://github.com/boode-hub/te
Support:    https://buymeacoffee.com/boode

Licences for the built-in fonts and the logo are in licenses\.
