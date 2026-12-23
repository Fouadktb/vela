These four-second test patterns and sine tones were generated locally with
FFmpeg. The hand-written master deliberately references two missing renditions
to verify variant and default audio selection.

```sh
ffmpeg -f lavfi -i testsrc=size=96x64:rate=8 -f lavfi -i sine=frequency=440:sample_rate=24000 -t 4 -g 8 -pix_fmt yuv420p -c:v libx264 -crf 32 -c:a aac -b:a 24k -f hls -hls_time 1 -hls_flags single_file -hls_playlist_type vod ts.m3u8
ffmpeg -i ts.m3u8 -c copy -an -hls_time 1 -hls_segment_type fmp4 -hls_playlist_type vod video.m3u8
ffmpeg -i ts.m3u8 -c copy -vn -hls_time 1 -hls_flags single_file -hls_playlist_type vod audio.m3u8
```
