// packets ADDRESS [OPTION VALUE]: prints a digest of every packet.
#include <stdio.h>

#include <libavformat/avformat.h>
#include <libavutil/md5.h>
#include <libavutil/mem.h>

int main(int count, char **words)
{
    AVFormatContext *input = NULL;
    AVDictionary *options = NULL;
    AVPacket *packet = av_packet_alloc();
    struct AVMD5 *md5 = av_md5_alloc();
    uint8_t digest[16];
    int packets = 0;

    if (count < 2)
        return 2;
    for (int i = 2; i + 1 < count; i += 2)
        av_dict_set(&options, words[i], words[i + 1], 0);
    if (avformat_open_input(&input, words[1], NULL, &options) < 0)
        return 1;
    av_md5_init(md5);
    for (; av_read_frame(input, packet) >= 0; av_packet_unref(packet), packets++)
        av_md5_update(md5, packet->data, packet->size);
    av_md5_final(md5, digest);
    for (int i = 0; i < 16; i++)
        printf("%02x", digest[i]);
    printf(" of %d packets\n", packets);
    avformat_close_input(&input);
    return packets == 0;
}
