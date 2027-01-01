// copy FROM TO: one FFmpeg address to another, at a stream's pace.
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#include <libavformat/avformat.h>

int main(int count, char **words)
{
    uint8_t bytes[1316];
    AVIOContext *from = NULL, *to = NULL;
    AVDictionary *options = NULL;
    int size, result;

    if (count < 3)
        return 2;
    avformat_network_init();
    for (int i = 3; i + 1 < count; i += 2)
        av_dict_set(&options, words[i], words[i + 1], 0);
    if ((result = avio_open2(&to, words[2], AVIO_FLAG_WRITE, NULL, NULL)) < 0 ||
        (result = avio_open2(&from, words[1], AVIO_FLAG_READ, NULL, &options)) < 0) {
        fprintf(stderr, "copy: %s\n", av_err2str(result));
        return 1;
    }
    while ((size = avio_read_partial(from, bytes, sizeof(bytes))) > 0) {
        avio_write(to, bytes, size);
        avio_flush(to);
        usleep(1000);
    }
    avio_closep(&from);
    // What an SRT listener still holds back is lost once the sender is gone.
    if (!strncmp(words[2], "srt:", 4))
        sleep(3);
    return avio_closep(&to) < 0;
}
