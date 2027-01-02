# Evo-tests: спорные находки («то ли фича, то ли баг»)

Файл собирается автономным циклом `evo-tests` в ветке `feat/stage4-lowbw-and-backlog`. Сюда попадают неоднозначные места поведения/UX, которые не правились вслепую без решения пользователя.

## Android и мобильный UI (Stage 3 + Stage 4)

1. **Кнопка «Звук демки» в `Survival` видна даже без аудио-дорожки демки** (`crates/rudis-ui/src/mobile/call.rs:509-510,854-893`)
   - **Поведение сейчас:** при активной демке в `Survival` кнопка «Звук демки» рисуется всегда, независимо от того, публикует ли отправитель `SCREEN_SHARE_AUDIO`. Тап переключает подсветку кнопки, но звука нет и пояснения нет.
   - **Вопрос:** скрывать/дизейблить кнопку, пока у демки нет аудио-трека, или оставить всегда доступной как «предпочтение: включать звук демки, когда появится»?

2. **В `Survival` нет индикации ошибки загрузки фото и отмены во время `Loading`** (`crates/rudis-ui/src/mobile/chat_feed.rs:621-644`)
   - **Поведение сейчас:** после `AttachmentLoadState::Failed` карточка молча возвращается к виду «Фото · N КБ» (без «Ошибка, повторить»), а повторный тап во время `Loading` не отменяет долгую загрузку.
   - **Вопрос:** показывать явный бейдж ошибки и/или отменять загрузку повторным тапом во время `Loading`?

3. **Переход `Normal → Survival` в середине звонка сохраняет `autoSubscribe = true` на текущем `Room`** (`android/app/src/main/java/dev/rudis/app/LiveKitBridge.kt:880`)
   - **Поведение сейчас:** реконнект не выполняется (чтобы не рвать голос), поэтому новые видео-треки вошедших участников на мгновение автоподписываются LiveKit SDK, пока арбитр не отпишет их.
   - **Вопрос:** допустим ли этот короткий всплеск трафика ради бесшовного голоса, или при жёстком `Survival` лучше переподключаться с `autoSubscribe = false`?

4. **VPN поверх мобильной сети без проброса `TRANSPORT_CELLULAR` классифицируется как `unknown`** (`android/app/src/main/java/dev/rudis/app/RudisApp.kt:169-184`)
   - **Поведение сейчас:** если Android VPN скрывает `TRANSPORT_CELLULAR` в `NetworkCapabilities`, `Auto` видит транспорт как `Unknown` и не запускает мягкий 2-секундный `Probe` при входе в звонок (хотя динамическая деградация по RTC stats всё равно сработает).
   - **Вопрос:** считать ли `TRANSPORT_VPN` без `TRANSPORT_WIFI`/`TRANSPORT_ETHERNET` мобильным/потенциально медленным (запускать `Probe`), или оставить `Unknown` (без лишнего `Probe` на Wi-Fi + VPN)?

## Сквозные E2E-сценарии (Desktop + Mobile)

5. **На Android экран `ScreenId::Call` остаётся открытым после завершения звонка собеседником** (`crates/rudis-ui/src/mobile/mod.rs:684-697`, `crates/rudis-ui/src/mobile/call.rs:629-641`)
   - **Поведение сейчас:** локальная кнопка сброса закрывает `ScreenId::Call` (`call.rs:340`), а удалённый `CallEnded` оставляет пользователя на экране «Нет активного звонка» с нижним доком.
   - **Вопрос:** автоматически закрывать `ScreenId::Call` при удалённом завершении звонка (как при локальном сбросе), или оставлять экран с явным статусом «Звонок завершён»?

6. **Переключение `Авто → 12–15 КБ/с` во время `Probe` включает отложенную камеру в `Survival`** (`crates/rudis-core/src/network_mode.rs:196`, `crates/rudis-core/src/runtime_lowbw.rs:345`)
   - **Поведение сейчас:** если пользователь на Cellular запустил видеозвонок (камера отложена на 2 с `Probe`) и вручную переключился в `12–15 КБ/с`, `probe_pending` сбрасывается в `false`, и отложенная камера включается уже в `Survival` (если канал ещё не ушёл в `SuspendedForVoice`).
   - **Вопрос:** это ожидаемо (пользователь просил камеру, а в `Survival` камера 320×180@8fps допустима пока канал ≥45 кбит/с), или ручное включение `12–15 КБ/с` должно отменять отложенный старт камеры?

7. **На Desktop полноэкранный просмотр фото (`image_viewer_attachment`) не закрывается при программном `SelectChat`** (`crates/rudis-ui/src/chat_feed.rs:730-775`)
   - **Поведение сейчас:** переключение чата из уведомления или при кике/удалении чата оставляет открытым lightbox картинки из предыдущего чата.
   - **Вопрос:** всегда закрывать lightbox при смене `selected_chat_id`, или сохранять, пока пользователь сам не закроет его?

## Android JNI/Kotlin и macOS (Волна 3 `evo-tests`)

8. **Android: при `Disconnected` не сбрасываются `active_tile_sub` / `tile_decoder` / `published_tracks`** (`crates/rudis-android/src/media_lowbw.rs:506-528`, `crates/rudis-android/src/lib.rs:398`)
   - **Поведение сейчас:** последний декодированный тайл остаётся на экране, а `poll_tile_ack_keepalive` шлёт `publishData` каждые 3с в офлайне (логируя ворнинги), зато после `Reconnected` поток тайлов продолжает обновляться без повторного `WantTiles`.
   - **Вопрос:** паузить keepalive-отправку на время `Disconnected` (сохраняя последний кадр), или сбрасывать подписку полностью?

9. **Android: `join_room` вызывает JNI `joinRoom` напрямую на Tokio worker-потоке** (`crates/rudis-android/src/media.rs:1148-1154`, `android/app/src/main/java/dev/rudis/app/LiveKitBridge.kt:408-413`)
   - **Поведение сейчас:** при оставшейся предыдущей комнате `cleanupRoomResources` может заблокировать `runBlocking` до 2.5с прямо на Tokio worker-потоке (без `spawn_blocking`).
   - **Вопрос:** выносить ли JNI `joinRoom` в `spawn_blocking` (или сделать очистку полностью асинхронной в Kotlin) для гарантии неблокирующего Tokio?

10. **macOS: `list_audio_app_sources()` фильтрует по `win.isOnScreen()`** (`crates/rudis-rtc/src/screen_capture/macos.rs:647,685-698`)
    - **Поведение сейчас:** свёрнутые приложения или приложения на другом macOS Space (например, Spotify/браузер) не попадают в список аудиоисточников, хотя присутствуют в `content.applications()`.
    - **Вопрос:** строить список аудиоисточников из `content.applications()` (включая свёрнутые/фоновые приложения) или оставить только видимые окна на текущем Space?

11. **macOS: закрытие/сворачивание расшаренного окна без `didStopWithError:`** (`crates/rudis-rtc/src/screen_capture/macos.rs:956-984`)
    - **Поведение сейчас:** завершение окна обрабатывается только через `stream:didStopWithError:`, но на части версий macOS ScreenCaptureKit при сворачивании окна просто перестаёт слать `SCFrameStatusComplete` без ошибки, замораживая последний кадр.
    - **Вопрос:** считать заморозку допустимой (пользователь просто свернул окно) или показывать плашку «Окно свёрнуто» / проверять наличие окна по таймеру?

12. **macOS: Input Monitoring после выдачи права в рантайме до перезапуска** (`crates/rudis-platform/src/hotkeys/macos.rs:672-716,772-779`)
    - **Поведение сейчас:** если пользователь выдал Input Monitoring в рантайме (`CGPreflightListenEventAccess() == true`), но macOS всё равно требует перезапуска приложения для `CGEventTapCreate`, статус перезаписывается с `PermissionRequired` на `Unavailable`.
    - **Вопрос:** оставлять `PermissionRequired` (или ввести статус «требуется перезапуск после выдачи прав»), чтобы пользователь понимал, почему глобальные хоткеи ещё не работают?

13. **Desktop `Survival`: повторный клик по грузящемуся фото и подпись фазы `Probe` в настройках сети** (`crates/rudis-ui/src/chat_feed.rs:2089-2109`, `crates/rudis-ui/src/settings_network_tab.rs:186-192`)
    - **Поведение:** в `Survival` повторный клик по фото в состоянии `Loading` шлёт дубликат `RequestImagePreview` вместо отмены загрузки (аналог мобильного пункта #2), а на вкладке «Сеть» в подписи текущего режима не выделяется отдельно фаза `Probe`.
    - **Вопрос:** делать ли повторный клик по `Loading` отменой загрузки (и показывать ли отдельно «Замер канала…» для `Probe`)?

14. **Авто-пауза локальной камеры арбитром в `Survival` не обновляет `camera_on` в сигналинге звонка** (`crates/rudis-core/src/runtime_lowbw.rs:295-312`)
    - **Поведение:** при падении канала ниже 45 кбит/с арбитр шлёт `PauseLocalCamera` (и позже `ResumeLocalCamera`), но не отправляет `UpdateCallStateRequest { camera_on }`, из-за чего у собеседников плитка участника остаётся в статусе `camera_on = true` (замершая/пустая плитка вместо аватара).
    - **Вопрос:** нужно ли синхронизировать `camera_on = false` с сервером при временной авто-паузе канала, или оставлять как есть, чтобы у собеседников не прыгал layout и плитка автоматически оживала при восстановлении скорости?

15. **Android `AvatarPickedFile` читает файл до 16 МБ синхронно на UI/GL-потоке** (`crates/rudis-android/src/ui_session.rs:682-691`)
    - **Поведение:** при выборе аватара из галереи `std::fs::read(&path)` выполняется синхронно на UI-потоке (нарушение инварианта «никакого disk I/O на render-потоке», возможен фриз кадра на медленном хранилище).
    - **Вопрос:** выносить чтение файла в фоновую задачу/поток?

16. **Android `set_audio_output` эмитит `AudioOutputSwitched` даже если устройство не найдено** (`crates/rudis-android/src/media.rs:1079-1086`, `android/app/src/main/java/dev/rudis/app/LiveKitBridge.kt:712-724`)
    - **Поведение:** если выбранный `device_id` уже отключён (`match == null` в Kotlin), Rust всё равно оптимистично эмитит `AudioOutputSwitched(device_id)` вместо возврата ошибки/актуального устройства.
    - **Вопрос:** перевести подтверждение `AudioOutputSwitched` строго на ответ от `AudioOutputObserver` / Kotlin?

17. **Android: двойная эмиссия `connected` и `emitRemoteParticipantsInventory` при первичном входе в комнату** (`android/app/src/main/java/dev/rudis/app/LiveKitBridge.kt:1000-1003,1319-1325`)
    - **Поведение:** при первом подключении к LiveKit оба события отправляются из `RoomEvent.Connected` и повторно из `connectAndPublishInitial`.
    - **Вопрос:** оставить как идемпотентную страховку или дедуплицировать?

18. **Сервер: `PUT /chunk` на `aborted`-загрузке возвращает `409 Conflict` вместо `410 Gone`** (`crates/rudis-server/src/routes_uploads.rs:583-586`)
    - **Поведение:** `init_upload` (`368`), `complete_upload` (`732`) и гонка `rows_affected == 0` в том же `upload_chunk` (`669-671`) возвращают `410 Gone`, а явная ветка `status == "aborted"` в `upload_chunk` возвращает `409 Conflict`.
    - **Вопрос:** унифицировать статус `aborted` везде на `410 Gone`?

19. **Low-bw `spawn_upload_attachment_from_path_lowbw` читает весь файл в RAM перед чанкованной загрузкой** (`crates/rudis-core/src/runtime_lowbw.rs:930-946`)
    - **Поведение:** несмотря на чанкованную загрузку на сервер, файл сначала целиком загружается в память (`tokio::fs::read`), что при крупных файлах (до 1 GiB) грозит OOM на мобильных устройствах.
    - **Вопрос:** перевести `upload_attachment_resumable` на потоковое чтение чанков с диска (по `offset`) без загрузки всего файла в RAM?

## Windows, macOS и Android (Волна 6 `evo-tests`)

20. **Тумблер «Отключить аппаратный H.264 (MFT)» не действует на уже идущий screen share и не выставляет `LK_DISABLE_MF`** (`crates/rudis-rtc/src/bin/media_worker.rs:537-538`, `crates/rudis-rtc/src/screen_share_remote.rs:689-716`, `vendor/webrtc-sys/src/mf/mf_encoder_factory.cpp:367-390`)
    - **Поведение:** переключение тумблера в настройках не перезапускает активный screen share и не пробрасывает `LK_DISABLE_MF` в процесс `media_worker`/MFT-фабрику энкодеров.
    - **Вопрос:** должен ли тумблер сразу пересоздавать энкодер/перезапускать screen share с `LK_DISABLE_MF`, или явно предупреждать о применении со следующего запуска демки/звонка?

21. **macOS `DisplayExcludingRudis` использует `excludingWindows` вместо `excludingApplications`** (`crates/rudis-rtc/src/screen_capture/macos.rs:85,958-968`)
    - **Поведение:** при старте захвата дисплея исключается фиксированный список текущих окон Rudis (`excludingWindows`), поэтому новые окна и попапы Rudis, открытые после старта захвата, попадают в трансляцию.
    - **Вопрос:** перейти на `excludingApplications` для процесса Rudis (исключая все будущие окна/попапы автоматически), или оставить снимок `excludingWindows`?

22. **Android `POST_NOTIFICATIONS` при отказе на входе в сессию повторно запрашивается при первом звонке** (`android/app/src/main/java/dev/rudis/app/MainActivity.kt:175-178,700-706`)
    - **Поведение:** флаг `CallPermissionGate.askedNotificationsOnce` хранится только в памяти и не сверяется с `SharedPreferences`, из-за чего после отказа при входе в сессию приложение снова показывает системный запрос при первом звонке.
    - **Вопрос:** синхронизировать `askedNotificationsOnce` с `SharedPreferences` (не спрашивать повторно после отказа на входе), или повторный запрос при первом звонке желателен как контекстное напоминание?

23. **Android: кнопка скрепки (`OpenAttach`) открывает только `OpenPhotoPicker`, а не общий выбор файлов** (`crates/rudis-ui/src/mobile/chat.rs:541-543`, `crates/rudis-android/src/ui_session.rs`, `android/app/src/main/java/dev/rudis/app/MainActivity.kt:753-778`)
    - **Поведение:** `OpenFilePicker` и `open_file` уже реализованы в Kotlin, но `OpenAttach` в мобильном UI/сессии эмитит только `OpenPhotoPicker`, не давая прикрепить произвольный файл.
    - **Вопрос:** показывать меню выбора («Фото/видео» / «Файл») по скрепке, или оставить по умолчанию `OpenPhotoPicker`?

24. **Android: `selection_start`/`selection_end` из `Fields.kt` игнорируются при вставке эмодзи** (`crates/rudis-android/src/ui_session.rs:647-651`)
    - **Поведение:** передаваемые из Android-поля ввода позиции курсора/выделения не применяются в `ui_session.rs`, поэтому вставка эмодзи из встроенного пикера всегда дописывает символ в конец строки.
    - **Вопрос:** вставлять эмодзи в текущую позицию курсора/выделения (синхронизируя `selection_start`/`selection_end` обратно в `Fields.kt`), или текущее дописывание в конец временно допустимо?

## Android, Mobile UI и RTC (Волна 7 `evo-tests`)

25. **Android: после одобрения входа в звонок (`CallJoinApproved`) экран звонка не открывается автоматически** (`crates/rudis-android/src/ui_session.rs:757-764`)
    - **Поведение:** после `RequestCallJoin` → `CallJoinApproved` пользователь остаётся на `ScreenId::Chats`/`ScreenId::Chat` и должен вручную тапнуть верхний баннер звонка, чтобы открыть `ScreenId::Call`.
    - **Вопрос:** автоматически открывать `ScreenId::Call` при одобрении звонка, или оставлять пользователя в текущем экране с баннером сверху?

26. **Android: создание нового ЛС/группы оставляет пользователя в списке чатов** (`crates/rudis-ui/src/mobile/chats_sheet.rs:47-55,85-95`)
    - **Поведение:** после создания нового ЛС или группы шторка закрывается, и пользователь остаётся на `ScreenId::Chats`, не переходя автоматически в созданный чат.
    - **Вопрос:** открывать созданный чат сразу (по `ChatCreated`/обновлению списка), или оставлять в списке чатов?

27. **Desktop RTC: снижение `NATIVE_AUDIO_STREAM_QUEUE_FRAMES` с `3` до `2` (20 мс) в Opt-Wave 1** (`crates/rudis-rtc/src/bin/media_worker.rs:103`)
    - **Поведение:** экономит ~10 мс задержки на стабильной сети, но уменьшает запас буфера очереди аудио-потока против джиттера планировщика ОС/Wi-Fi/Bluetooth до 20 мс (на живых Bluetooth/Wi-Fi устройствах не замерено).
    - **Вопрос:** оставить `2` кадра ради минимальной задержки в `Normal` или вернуть `3` кадра как более безопасный запас под шумные Wi-Fi/BT-соединения?

## Android и Server (Волна 8 `evo-tests`)

28. **Android: оптимистичный выход из экрана чата при «Выйти из группы»** (`crates/rudis-ui/src/mobile/chat_sheet.rs:77-82`)
    - **Поведение:** тап по «Выйти из группы» сразу закрывает экран чата (`pop_chat = true`) до ответа сервера; при потере сети пользователя выбрасывает в список чатов, где группа всё ещё остаётся.
    - **Вопрос:** ждать подтверждения сервера (`remove_chat` в `snapshot.chats`, после чего экран чата закроется автоматически через `sync_chat_lifecycle`), или оставлять мгновенный оптимистичный выход?

29. **Сервер: при отмене `ringing` DM-звонка инициатором (`leave_call`) строка `call_participants` адресата остаётся в `state = 'ringing'`** (`crates/rudis-server/src/routes_calls.rs:1126-1143`)
    - **Поведение:** в отличие от `decline_call` (`696-702`) и `reconcile_calls_once` (`91-97`), которые переводят всех `'ringing'`/`'joined'` участников в `'left'`, отмена через `leave_call` обновляет только инициатора и завершает `calls.status = 'ended'`. На живых запросах маскируется фильтром `calls.status IN ('ringing', 'active')`, но оставляет неконсистентную строку в `call_participants`.
    - **Вопрос:** унифицировать `leave_call` при завершении звонка на перевод всех оставшихся `'ringing'`/`'joined'` участников в `'left'`?

## Android, Desktop и Server (Волна 10 `evo-tests`)

30. **Android `MediaViewer`: замена превью на оригинал переаплоадит текстуру только при изменении `(width, height)`** (`crates/rudis-ui/src/mobile/media_viewer.rs:365-378`, `crates/rudis-ui/src/mobile/image_cache.rs:198-205`)
    - **Поведение:** `ImageTextureCache::get_or_upload` сверяет ключ `(attachment_id, width, height)`. В редком случае, когда превью и оригинал совпали по размерам (например, оригинал ровно 480px, но с другим качеством/пересжатием), в `MediaViewer` останется старая текстура превью.
    - **Вопрос:** добавить в ключ текстуры флаг `is_preview` / поколение, или считать совпадение размеров достаточным?

31. **Android `PendingNotificationTarget::Call` сбрасывается сразу при `active_call.is_none()`** (`crates/rudis-android/src/ui_session.rs:863-878`)
    - **Поведение:** в отличие от `Chat` (который ждёт `snapshot.chats_loaded`), переход по пушу звонка очищает `pending_notification_target = None` сразу при `active_call.is_none()`, даже если сессия ещё восстанавливается после cold start / recreate.
    - **Вопрос:** ждать загрузки начального snapshot (с таймаутом), или сбрасывать сразу, чтобы не открывать устаревший звонок?

32. **Desktop `Normal`: клик по ещё не загруженной картинке шлёт одновременно `RequestImagePreview` и `RequestImageOriginal`** (`crates/rudis-ui/src/chat_feed.rs:2125-2139`)
    - **Поведение:** даёт быстрый 480px placeholder до прихода оригинала, но в `Normal`-режиме тратит лишний HTTP-запрос и серверный транскод превью для картинки, оригинал которой уже качается параллельно.
    - **Вопрос:** оставить двойной запрос для мгновенного placeholder'а или в `Normal` запрашивать только `RequestImageOriginal`?

33. **Сервер: `upload_attachment` и `complete_upload` берут `lock_chat_sequences` (`FOR UPDATE` на чат) при вставке в `attachments`** (`crates/rudis-server/src/routes_attachments.rs:647`, `crates/rudis-server/src/routes_uploads.rs:902`)
    - **Поведение:** вставка вложения не выделяет `seq` сообщения, но сериализуется с отправкой сообщений в тот же чат (защищает от гонки с удалением/выходом из чата, но создаёт contention при массовых загрузках в активный чат).
    - **Вопрос:** ослабить блокировку до `FOR KEY SHARE` / проверки membership без `FOR UPDATE`, или оставить `lock_chat_sequences` ради строгой сериализации?



