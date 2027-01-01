// Prints a digest of what libavutil's ciphers give, the same for FFmpeg's own and CommonCrypto's.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavutil/aes.h>
#include <libavutil/aes_ctr.h>
#include <libavutil/des.h>
#include <libavutil/md5.h>
#include <libavutil/mem.h>

enum { MOST = 4096 };

static uint32_t state = 1;
static uint8_t text[MOST], out[MOST], iv[16];

static void fill(uint8_t *bytes, int count)
{
    for (int i = 0; i < count; i++) {
        state = state * 1664525 + 1013904223;
        bytes[i] = state >> 24;
    }
}

int main(void)
{
    struct AVMD5 *md5 = av_md5_alloc();
    struct AVAES *aes = av_aes_alloc();
    struct AVDES *des = av_des_alloc();
    struct AVAESCTR *ctr = av_aes_ctr_alloc();
    uint8_t key[32], digest[16];

    av_md5_init(md5);
    for (int round = 0; round < 400; round++) {
        int decrypt = round & 1, chained = round & 2, in_place = round & 4;
        int blocks = 1 + round % 100, bytes = 1 + round * 7 % MOST;
        uint8_t *to = in_place ? text : out;

        fill(key, sizeof(key));
        fill(text, sizeof(text));
        fill(iv, sizeof(iv));
        if (av_aes_init(aes, key, 128 + 64 * (round % 3), decrypt) < 0)
            return 1;
        av_aes_crypt(aes, to, text, blocks, chained ? iv : NULL, decrypt);
        av_md5_update(md5, to, blocks * 16);
        av_md5_update(md5, iv, sizeof(iv));

        fill(text, sizeof(text));
        if (av_des_init(des, key, round % 3 ? 192 : 64, decrypt) < 0)
            return 1;
        av_des_crypt(des, to, round % 5 ? text : NULL, blocks, chained ? iv : NULL, decrypt);
        av_md5_update(md5, to, blocks * 8);
        av_md5_update(md5, iv, sizeof(iv));
        av_des_mac(des, out, text, blocks);
        av_md5_update(md5, out, 8);

        fill(text, sizeof(text));
        av_aes_ctr_init(ctr, key);
        av_aes_ctr_set_full_iv(ctr, iv);
        av_aes_ctr_crypt(ctr, to, text, bytes / 3);
        av_aes_ctr_crypt(ctr, to + bytes / 3, text + bytes / 3, bytes - bytes / 3);
        av_md5_update(md5, to, bytes);
        av_md5_update(md5, av_aes_ctr_get_iv(ctr), 16);
    }
    av_md5_final(md5, digest);
    for (int i = 0; i < 16; i++)
        printf("%02x", digest[i]);
    printf("\n");
    return 0;
}
