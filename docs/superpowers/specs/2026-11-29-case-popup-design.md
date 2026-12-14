# Case popup prototype

Approved in chat: recreate AirPodsDesktop's case-opening experience in WPods, without porting Qt or requiring accurate 3D assets.

Use the existing WinForms/WebView2 popup. Preserve nearby connection offers and their actions. For already connected pairs, display an informational card when a validated proximity advertisement reports a case opening with a bud in the case. Update its batteries without restarting its lifetime. Hide on case closure, manual dismissal, or after 12 seconds; repeated open advertisements must not reopen a dismissed or expired card. Prioritize existing nearby offers over informational cards.

Draw a simplified white case and two buds with CSS. Animate the lid and bud reveal once per presentation. Respect reduced motion, light/dark themes, keyboard dismissal and existing focus rules. Unknown battery values remain absent rather than fabricated.

Provide a tray preview command and a standalone `--popup-preview` mode with clearly labelled simulated data; neither preview may connect to devices. The standalone preview must work without the Bluetooth helper DLLs or background service.

Validate the lifecycle with hardware-independent tests, compile TypeScript and C#, and exercise the actual popup renderer in a browser. Real BLE events require testing with paired AirPods and are outside hardware-free verification.

## Connection continuity update

User requested keeping the same card through automatic or explicit connection, with no automatic main-window activation. Preserve connected nearby offers, keep their artwork and batteries for a 12-second post-connection inspection period, and add an explicit Open WPods button plus Ctrl+O while the popup is focused. Full-app popups advertise the main-window capability; the standalone demo does not. Background launches must not activate an existing instance. A test launcher detects a different installed executable instead of silently activating it.
