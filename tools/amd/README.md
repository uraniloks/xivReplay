# Захват монитора на AMD

`xiv-amd-v1.exe` — отдельная сборка FFmpeg 9.1 для Windows x64. В ней добавлен
фильтр `xiv_nv12` под LGPL-2.1-or-later. Исходные модули Desktop Duplication,
AMF, AAC и записи сегментов оставлены без изменений. Для самой программы и
всех остальных режимов по-прежнему нужны обычные FFmpeg и FFprobe.

Фильтр рассчитан на обычный BGRA-выход `ddagrab` при исходном разрешении
монитора. Он использует D3D11 Shader Model 5 и записывает яркость и цветность
в обе плоскости NV12 за один проход. Для SDR применяются полный диапазон
и коэффициенты BT.709. Включение `SHADER=1` на устройстве позволяет читать
исходную текстуру прямо на видеокарте. При получении ссылки на тот же буфер
кадра фильтр повторно передаёт готовую текстуру с текущей меткой времени.
Ссылка на предыдущий вход удерживается до сравнения, чтобы повторное
использование адреса из пула не считалось повтором кадра.

## Сборка

Нужны Python 3.12+, w64devkit (gcc, sh, make), NASM и Windows с D3DCompiler 47.
Для проверки использовались Python 3.12, w64devkit 2.11.0 и NASM 3.02.
Добавь каталог `bin` из w64devkit в начало PATH и укажи путь к NASM.
Используй новый каталог сборки с коротким путём без пробелов.

Для сборки из репозитория xivReplay выполни в корне проекта

```powershell
git clone --branch n9.1 --depth 1 https://github.com/FFmpeg/FFmpeg.git target/ffmpeg-src
git clone --branch v1.5.3 --depth 1 --sparse --filter=blob:none https://github.com/GPUOpen-LibrariesAndSDKs/AMF.git target/amf-sdk
git -C target/amf-sdk sparse-checkout set amf/public/include
python tools/amd/build.py --ffmpeg target/ffmpeg-src --amf target/amf-sdk --work target/amd-build --out tools
python tools/amd/test_worker.py tools/xiv-amd-v1.exe
```

Скрипт извлекает закреплённые версии по хешам коммитов и сам регистрирует
фильтр. Каталоги Git остаются без изменений. Для сборки без сети распакуй
`xiv-amd-v1-source.tar.xz` и выполни в каталоге рядом с `vendor`

```powershell
python build.py --work build --out output
python test_worker.py output/xiv-amd-v1.exe --tools D:\xivReplay\tools
```

Для теста нужна AMD с AMF. Если она не первая, передай `--adapter 1` или
другой индекс DXGI. Проверка сравнивает результат с `vpp_amf` на шуме,
градиенте и контрастных блоках. Затем проверяет время и содержимое каждого
кадра после кодирования серии повторов и смены картинки. Используются
только синтетические данные.

В поставку входят исполняемый файл, уведомления о лицензиях и полный
архив исходников. Все три файла помещаются в каталог `tools` рядом с
обычной сборкой FFmpeg. Если модуль отсутствует, приложение использует
штатный способ захвата.
