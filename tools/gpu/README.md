# Захват монитора на AMD и NVIDIA

`xiv-gpu-v2.exe` — отдельная сборка FFmpeg 9.1 для Windows x64 под
LGPL-2.1-or-later. В неё добавлен фильтр `xiv_nv12`. Исходные модули
Desktop Duplication, AMF, NVENC, AAC и записи сегментов не меняются.
В комплект приложения по-прежнему нужны обычные FFmpeg и FFprobe.

## Как это работает

При захвате всего монитора в исходном разрешении `ddagrab` выдаёт текстуры
BGRA. Параметр `SHADER=1` даёт шейдеру D3D11 доступ к текстуре. За один
проход он записывает компоненты яркости и цветности NV12.

| Настройка фильтра | Куда передаётся результат | Цвет SDR |
| --- | --- | --- |
| `xiv_nv12` | AMF на том же адаптере | BT.709, полный диапазон |
| `xiv_nv12=mode=nvenc` | NVENC на том же адаптере, текстура D3D11 | BT.601, ограниченный диапазон |
| `xiv_nv12=mode=hybrid` | NVENC на другом адаптере, через оперативную память | BT.601, полный диапазон |

Для режима `hybrid` одна новая картинка занимает 1,5 байта на пиксель
вместо 4 в BGRA. Учитывается объём полезных данных без выравнивания строк.
При повторе кадра Desktop Duplication фильтр использует уже готовую картинку
с новой меткой времени. Он удерживает ссылку на входной буфер до следующего
сравнения. Адрес текстуры служит только для повторного использования объектов
D3D11. В кэше до четырёх входных и восьми выходных наборов привязок.
При закрытии фильтра или смене устройства привязки освобождаются.

Для NVENC сохранены пресет p2, CBR, отключённые B-кадры и упреждающий
анализ. Очередь выдачи кадров ограничена параметром `-delay:v 2`. Размер
кадра фиксируется при запуске. Для отдельных окон, программного захвата
и смены разрешения используется штатный FFmpeg. Если модуль отсутствует
или драйвер отклонил фильтр, программа может продолжить работу прежним
способом. При отказе драйвера проверяются также адаптеры без мониторов.

## Сборка

Нужны Python 3.12+, w64devkit с GCC, sh, make и pkg-config, NASM и
Windows с D3DCompiler 47. Сборка проверялась с Python 3.12, w64devkit
2.11.0 и NASM 3.02. Добавь каталог `bin` из w64devkit в начало PATH и
укажи путь к NASM. Выбери новый каталог сборки с коротким путём без пробелов.

Для сборки из репозитория xivReplay выполни в корне проекта

```powershell
git clone --branch n9.1 --depth 1 https://github.com/FFmpeg/FFmpeg.git target/ffmpeg-src
git clone --branch v1.5.3 --depth 1 --sparse --filter=blob:none https://github.com/GPUOpen-LibrariesAndSDKs/AMF.git target/amf-sdk
git -C target/amf-sdk sparse-checkout set amf/public/include
git clone --branch n12.1.14.0 --depth 1 https://github.com/FFmpeg/nv-codec-headers.git target/nv-codec-headers
python tools/gpu/build.py --ffmpeg target/ffmpeg-src --amf target/amf-sdk --nv-headers target/nv-codec-headers --work target/gpu-build --out tools
```

Скрипт извлекает закреплённые версии по хешам коммитов и сам регистрирует
фильтр. Каталоги Git остаются без изменений. Для сборки без сети распакуй
`xiv-gpu-v2-source.tar.xz` и выполни в каталоге рядом с `vendor`

```powershell
python build.py --work build --out output
python test_nvenc.py output/xiv-gpu-v2.exe --tools D:\xivReplay\tools
```

В поставку входят исполняемый файл, уведомления о лицензиях и полный
архив исходников. Все три файла помещаются в каталог `tools` рядом с
обычной сборкой FFmpeg. Для упаковки запусти `build.ps1` из корня проекта.

## Проверка без захвата экрана и звука

Все тесты ниже используют сгенерированные кадры. Команды запускаются из
корня проекта. Параметр `--adapter` задаёт номер DXGI-адаптера монитора.
По умолчанию используется 0. Для проверки кодирования нужны драйвер
и видеокарта, поддерживающие выбранный режим.

```powershell
# Цвета, повторы и повторное использование текстур на D3D11 без NVENC
python tools/gpu/test_nvenc.py tools/xiv-gpu-v2.exe

# Монитор на NVIDIA. Обязательное кодирование и декодирование старого и нового пути
python tools/gpu/test_nvenc.py tools/xiv-gpu-v2.exe --nvenc direct

# Монитор на Intel или AMD, отдельный кодировщик NVIDIA
python tools/gpu/test_nvenc.py tools/xiv-gpu-v2.exe --nvenc hybrid

# Сравнение с vpp_amf, проверка H.264, цветов и временных меток на AMD
python tools/gpu/test_worker.py tools/xiv-gpu-v2.exe
```

Для сравнения времени при одинаковых параметрах запусти нужную команду.
Замер без ограничения скорости показывает длительность обработки.
При ограничении 60 кадрами/с сравнивай процессорное время из строки
`median CPU`. Это суммарное время потоков на кадр. Замеры выполняются на
четырёх сменяющихся текстурах и на неподвижном кадре. Каждый второй прогон
начинается с новой версии. Параметры `--runs`, `--frames` и `--size` позволяют
изменить длину теста и разрешение.

```powershell
# Только подготовка и чтение NV12 на адаптере монитора, без кодирования
python tools/gpu/benchmark.py tools/xiv-gpu-v2.exe --path readback
# С кодированием H.264 на NVIDIA
python tools/gpu/benchmark.py tools/xiv-gpu-v2.exe --path direct
python tools/gpu/benchmark.py tools/xiv-gpu-v2.exe --path hybrid
```

Для проверки восстановления записи на GeForce в репозитории есть отдельные
тесты Rust. Они используют тестовое видео и тишину. Запусти только подходящий
для своей конфигурации тест.

```powershell
cargo test --release --locked nvenc_conversion_failure_keeps_recording_and_two_track_replay -- --ignored --nocapture
cargo test --release --locked nvenc_hybrid_failure_keeps_recording_and_two_track_replay -- --ignored --nocapture
```
