// SPDX-License-Identifier: GPL-2.0-or-later
/* ctl_yfake: a control device with one element, "Audio Codec" (enumerated,
 * Kodi's IEC958_mode_codec names), for the off-box tests only: the laptop
 * has no YSE card to hold the user control the core creates on the box.
 *
 *   ctl.x { type yfake  file "/path" }     the value lives in that file
 */
#include <alsa/asoundlib.h>
#include <alsa/control_external.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "yse_shm.h"

static const char *const names[YSE_CODEC_COUNT] = {
	"2 CH PCM", "DTS RAW Mode", "Dolby Digital", "DTS", "DD+", "DTS-HD", "8 CH PCM", "TrueHD", "DTS-HD MA", "HIGH_SR_Stereo_PCM",
};

struct cfake {
	snd_ctl_ext_t ext;
	char file[200];
};

static unsigned int get_value(struct cfake *c)
{
	unsigned int v = 0;
	FILE *f = fopen(c->file, "r");
	if (f) {
		if (fscanf(f, "%u", &v) != 1)
			v = 0;
		fclose(f);
	}
	return v < YSE_CODEC_COUNT ? v : 0;
}

static int elem_count(snd_ctl_ext_t *ext) { (void)ext; return 1; }

static int elem_list(snd_ctl_ext_t *ext, unsigned int offset, snd_ctl_elem_id_t *id)
{
	(void)ext;
	if (offset)
		return -EINVAL;
	snd_ctl_elem_id_set_interface(id, SND_CTL_ELEM_IFACE_MIXER);
	snd_ctl_elem_id_set_name(id, "Audio Codec");
	return 0;
}

static snd_ctl_ext_key_t find_elem(snd_ctl_ext_t *ext, const snd_ctl_elem_id_t *id)
{
	(void)ext;
	return strcmp(snd_ctl_elem_id_get_name(id), "Audio Codec") ? SND_CTL_EXT_KEY_NOT_FOUND : 0;
}

static int get_attribute(snd_ctl_ext_t *ext, snd_ctl_ext_key_t key, int *type, unsigned int *acc, unsigned int *count)
{
	(void)ext;
	(void)key;
	*type = SND_CTL_ELEM_TYPE_ENUMERATED;
	*acc = SND_CTL_EXT_ACCESS_READWRITE;
	*count = 1;
	return 0;
}

static int get_enumerated_info(snd_ctl_ext_t *ext, snd_ctl_ext_key_t key, unsigned int *items)
{
	(void)ext;
	(void)key;
	*items = YSE_CODEC_COUNT;
	return 0;
}

static int get_enumerated_name(snd_ctl_ext_t *ext, snd_ctl_ext_key_t key, unsigned int item, char *name, size_t len)
{
	(void)ext;
	(void)key;
	if (item >= YSE_CODEC_COUNT)
		return -EINVAL;
	snprintf(name, len, "%s", names[item]);
	return 0;
}

static int read_enumerated(snd_ctl_ext_t *ext, snd_ctl_ext_key_t key, unsigned int *items)
{
	(void)key;
	items[0] = get_value(ext->private_data);
	return 0;
}

static int write_enumerated(snd_ctl_ext_t *ext, snd_ctl_ext_key_t key, unsigned int *items)
{
	struct cfake *c = ext->private_data;
	(void)key;
	if (items[0] >= YSE_CODEC_COUNT)
		return -EINVAL;
	int changed = items[0] != get_value(c);
	FILE *f = fopen(c->file, "w");
	if (!f)
		return -errno;
	fprintf(f, "%u\n", items[0]);
	fclose(f);
	return changed;
}

static int read_event(snd_ctl_ext_t *ext, snd_ctl_elem_id_t *id, unsigned int *mask)
{
	(void)ext;
	(void)id;
	(void)mask;
	return -EAGAIN;
}

static void cfake_close(snd_ctl_ext_t *ext)
{
	free(ext->private_data);
}

static const snd_ctl_ext_callback_t cb = {
	.elem_count = elem_count,
	.elem_list = elem_list,
	.find_elem = find_elem,
	.get_attribute = get_attribute,
	.get_enumerated_info = get_enumerated_info,
	.get_enumerated_name = get_enumerated_name,
	.read_enumerated = read_enumerated,
	.write_enumerated = write_enumerated,
	.read_event = read_event,
	.close = cfake_close,
};

SND_CTL_PLUGIN_DEFINE_FUNC(yfake)
{
	snd_config_iterator_t i, next;
	struct cfake *c = calloc(1, sizeof(*c));
	int err;
	(void)root;
	if (!c)
		return -ENOMEM;
	snd_config_for_each(i, next, conf) {
		snd_config_t *n = snd_config_iterator_entry(i);
		const char *id, *s;
		if (snd_config_get_id(n, &id) < 0)
			continue;
		if (!strcmp(id, "comment") || !strcmp(id, "type") || !strcmp(id, "hint"))
			continue;
		if (!strcmp(id, "file") && snd_config_get_string(n, &s) == 0) {
			snprintf(c->file, sizeof(c->file), "%s", s);
			continue;
		}
		SNDERR("ctl yfake: unknown field %s", id);
		free(c);
		return -EINVAL;
	}
	c->ext.version = SND_CTL_EXT_VERSION;
	c->ext.card_idx = 0;
	snprintf(c->ext.id, sizeof(c->ext.id), "YSE");
	snprintf(c->ext.driver, sizeof(c->ext.driver), "yfake");
	snprintf(c->ext.name, sizeof(c->ext.name), "yacer fake control");
	snprintf(c->ext.longname, sizeof(c->ext.longname), "yacer fake control");
	snprintf(c->ext.mixername, sizeof(c->ext.mixername), "yfake");
	c->ext.callback = &cb;
	c->ext.private_data = c;
	if ((err = snd_ctl_ext_create(&c->ext, name, mode)) < 0) {
		free(c);
		return err;
	}
	*handlep = c->ext.handle;
	return 0;
}

SND_CTL_PLUGIN_SYMBOL(yfake);
