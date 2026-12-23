# tg-hls-uploader (Fully Automated Pipeline)

Rust CLI: `extract` → watermark subtitle filter → `poster.jpg` → adaptive multi-quality `encode` (`auto`: 360p–2160p, ultrawide/8K aware) → adaptive HLS `chunk` (`10s → 5s → 2s` auto-shrink if > `--max-mb`) → 7-bot parallel `upload` → `--publish-dir` live auto-reload.

## Setup
```powershell
Copy-Item .env.example .env
# Set BOTS=tok1:@ch1,tok2:@ch2,... (each bot must be Admin with Post Messages)
```

## One-Command Full Automation
```powershell
.\target\release\tg-hls-uploader.exe pipeline "D:\Eagle Lite\Movie.mkv" `
  --work-dir "D:\Eagle Lite\work" `
  --publish-dir "D:\Eagle Lite\catalog" `
  --env .env `
  -q auto --seg 10 --max-mb 18 --cleanup
```

## Watch Mode (Drop Movie -> Auto-Ingest)
```powershell
.\target\release\tg-hls-uploader.exe watch "D:\Eagle Lite\inbox" `
  --work-dir "D:\Eagle Lite\work" `
  --publish-dir "D:\Eagle Lite\catalog" `
  --env .env `
  -q auto --seg 10 --max-mb 18 --cleanup
```

## Individual Commands
- `extract <input_video> [-o <out_dir>]`
- `encode <extracted_dir> [-q auto|2160p,1440p,1080p,720p,480p,360p] [--seg 10] [--max-mb 18] [--duration <secs>] [--skip-existing]`
- `chunk <extracted_dir> [--seg 10] [--max-mb 18]`
- `upload <hls_dir> [--env .env] [--video-id <id>] [--title <title>] [--skip-sub <id>] [--dry-run]`
