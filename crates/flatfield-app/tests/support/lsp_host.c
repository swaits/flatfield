/*
 * Offline LV2 host for the volume proof (tests/volume_proof.rs).
 *
 * Runs the same LSP plugins EasyEffects 8.3 hosts, the way its Lv2Wrapper
 * hosts them: control ports start at the plugin defaults, the ports the
 * preset sets are overwritten, audio in 0/1 = left/right, audio in 2/3 =
 * sidechain probe, input gain is a plain multiply before the plugin and
 * output gain a plain multiply after it. Never touches any audio device.
 *
 *   lsp_host list URI                     print the plugin's ports
 *   lsp_host run SPEC IN.f32 OUT.f32 METERS.f32
 *
 * SPEC lines:  rate R | block N | preroll FRAMES | stage URI |
 *              gain_in LIN | gain_out LIN | port SYMBOL VALUE | meter SYMBOL
 * IN/OUT are interleaved stereo float32. PREROLL frames of silence run
 * first (parameter ramps settle) and are not written. METERS gets, per
 * block, the value of every `meter` port in SPEC order.
 */
#include <lilv/lilv.h>
#include <lv2/atom/atom.h>
#include <lv2/buf-size/buf-size.h>
#include <lv2/core/lv2.h>
#include <lv2/options/options.h>
#include <lv2/parameters/parameters.h>
#include <lv2/urid/urid.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define MAX_STAGES 8
#define MAX_PORTS 1024
#define MAX_METERS 16
#define ATOM_CAP 65536

static char *uris[4096];
static unsigned n_uris;

static LV2_URID map_uri(LV2_URID_Map_Handle h, const char *uri) {
  (void)h;
  for (unsigned i = 0; i < n_uris; i++)
    if (!strcmp(uris[i], uri)) return i + 1;
  uris[n_uris] = strdup(uri);
  return ++n_uris;
}

static const char *unmap_uri(LV2_URID_Unmap_Handle h, LV2_URID u) {
  (void)h;
  return (u >= 1 && u <= n_uris) ? uris[u - 1] : NULL;
}

typedef struct {
  const LilvPlugin *plugin;
  LilvInstance *inst;
  float gain_in, gain_out;
  unsigned n_ports;
  float ctl[MAX_PORTS];
  int is_audio[MAX_PORTS], is_atom[MAX_PORTS], is_input[MAX_PORTS], is_ctl[MAX_PORTS];
  void *atom[MAX_PORTS];
  int ain[4], aout[2];
} Stage;

static LilvWorld *world;
static LilvNode *n_in, *n_out, *n_audio, *n_ctl, *n_atom;

static const LilvPlugin *find_plugin(const char *uri) {
  LilvNode *u = lilv_new_uri(world, uri);
  const LilvPlugin *p = lilv_plugins_get_by_uri(lilv_world_get_all_plugins(world), u);
  lilv_node_free(u);
  if (!p) {
    fprintf(stderr, "plugin not installed: %s\n", uri);
    exit(3);
  }
  return p;
}

static int port_index(const LilvPlugin *p, const char *sym) {
  LilvNode *s = lilv_new_string(world, sym);
  const LilvPort *port = lilv_plugin_get_port_by_symbol(p, s);
  lilv_node_free(s);
  return port ? (int)lilv_port_get_index(p, port) : -1;
}

static int list(const char *uri) {
  const LilvPlugin *p = find_plugin(uri);
  unsigned n = lilv_plugin_get_num_ports(p);
  float *mn = calloc(n, sizeof(float)), *mx = calloc(n, sizeof(float)), *df = calloc(n, sizeof(float));
  lilv_plugin_get_port_ranges_float(p, mn, mx, df);
  for (unsigned i = 0; i < n; i++) {
    const LilvPort *port = lilv_plugin_get_port_by_index(p, i);
    const char *kind = lilv_port_is_a(p, port, n_audio) ? "audio"
                       : lilv_port_is_a(p, port, n_ctl) ? "control"
                       : lilv_port_is_a(p, port, n_atom) ? "atom"
                                                         : "other";
    printf("%u %s %s %s default=%g min=%g max=%g\n", i,
           lilv_node_as_string(lilv_port_get_symbol(p, port)), kind,
           lilv_port_is_a(p, port, n_in) ? "in" : "out", df[i], mn[i], mx[i]);
  }
  return 0;
}

static void reset_atoms(Stage *s, LV2_URID seq, LV2_URID chunk) {
  for (unsigned i = 0; i < s->n_ports; i++) {
    if (!s->is_atom[i]) continue;
    LV2_Atom_Sequence *a = s->atom[i];
    if (s->is_input[i]) {
      a->atom.type = seq;
      a->atom.size = sizeof(LV2_Atom_Sequence_Body);
      a->body.unit = 0;
      a->body.pad = 0;
    } else {
      a->atom.type = chunk;
      a->atom.size = ATOM_CAP - sizeof(LV2_Atom);
    }
  }
}

int main(int argc, char **argv) {
  world = lilv_world_new();
  lilv_world_load_all(world);
  n_in = lilv_new_uri(world, LV2_CORE__InputPort);
  n_out = lilv_new_uri(world, LV2_CORE__OutputPort);
  n_audio = lilv_new_uri(world, LV2_CORE__AudioPort);
  n_ctl = lilv_new_uri(world, LV2_CORE__ControlPort);
  n_atom = lilv_new_uri(world, LV2_ATOM__AtomPort);
  if (argc == 3 && !strcmp(argv[1], "list")) return list(argv[2]);
  if (argc != 6 || strcmp(argv[1], "run")) {
    fprintf(stderr, "usage: lsp_host list URI | run SPEC IN OUT METERS\n");
    return 2;
  }

  FILE *spec = fopen(argv[2], "r");
  if (!spec) return perror("spec"), 2;
  static Stage st[MAX_STAGES];
  int ns = 0, meter_stage[MAX_METERS], meter_port[MAX_METERS], nm = 0;
  unsigned rate = 48000, block = 32;
  long preroll = 96000;
  char key[64], a[512];
  float v;
  /* Stage plugins are found as they are named; ports are applied after instantiation. */
  static char port_sym[MAX_STAGES][MAX_PORTS][64];
  static float port_val[MAX_STAGES][MAX_PORTS];
  static int n_set[MAX_STAGES];
  while (fscanf(spec, "%63s", key) == 1) {
    if (!strcmp(key, "rate")) {
      if (fscanf(spec, "%u", &rate) != 1) return 2;
    } else if (!strcmp(key, "block")) {
      if (fscanf(spec, "%u", &block) != 1) return 2;
    } else if (!strcmp(key, "preroll")) {
      if (fscanf(spec, "%ld", &preroll) != 1) return 2;
    } else if (!strcmp(key, "stage")) {
      if (fscanf(spec, "%511s", a) != 1 || ns == MAX_STAGES) return 2;
      st[ns].plugin = find_plugin(a);
      st[ns].gain_in = st[ns].gain_out = 1.0f;
      ns++;
    } else if (!strcmp(key, "gain_in")) {
      if (fscanf(spec, "%f", &v) != 1 || !ns) return 2;
      st[ns - 1].gain_in = v;
    } else if (!strcmp(key, "gain_out")) {
      if (fscanf(spec, "%f", &v) != 1 || !ns) return 2;
      st[ns - 1].gain_out = v;
    } else if (!strcmp(key, "port")) {
      if (fscanf(spec, "%63s %f", a, &v) != 2 || !ns) return 2;
      int k = ns - 1;
      if (port_index(st[k].plugin, a) < 0) {
        fprintf(stderr, "no port %s on stage %d\n", a, k);
        return 4;
      }
      strcpy(port_sym[k][n_set[k]], a);
      port_val[k][n_set[k]++] = v;
    } else if (!strcmp(key, "meter")) {
      if (fscanf(spec, "%511s", a) != 1 || !ns || nm == MAX_METERS) return 2;
      meter_stage[nm] = ns - 1;
      meter_port[nm] = port_index(st[ns - 1].plugin, a);
      if (meter_port[nm] < 0) {
        fprintf(stderr, "no meter port %s\n", a);
        return 4;
      }
      nm++;
    } else {
      fprintf(stderr, "bad spec key %s\n", key);
      return 2;
    }
  }
  fclose(spec);

  LV2_URID_Map map = {NULL, map_uri};
  LV2_URID_Unmap unmap = {NULL, unmap_uri};
  int32_t blk = (int32_t)block;
  float frate = (float)rate;
  LV2_Options_Option opts[] = {
      {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_PARAMETERS__sampleRate), sizeof(float),
       map_uri(NULL, LV2_ATOM__Float), &frate},
      {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__minBlockLength), sizeof(int32_t),
       map_uri(NULL, LV2_ATOM__Int), &blk},
      {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__maxBlockLength), sizeof(int32_t),
       map_uri(NULL, LV2_ATOM__Int), &blk},
      {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__nominalBlockLength), sizeof(int32_t),
       map_uri(NULL, LV2_ATOM__Int), &blk},
      {LV2_OPTIONS_INSTANCE, 0, 0, 0, 0, NULL}};
  LV2_Feature f_map = {LV2_URID__map, &map}, f_unmap = {LV2_URID__unmap, &unmap},
              f_opts = {LV2_OPTIONS__options, opts};
  const LV2_Feature *features[] = {&f_map, &f_unmap, &f_opts, NULL};
  LV2_URID seq = map_uri(NULL, LV2_ATOM__Sequence), chunk = map_uri(NULL, LV2_ATOM__Chunk);

  float *buf[2][2], *zero = calloc(block, sizeof(float)), *junk = calloc(block, sizeof(float));
  for (int i = 0; i < 2; i++)
    for (int c = 0; c < 2; c++) buf[i][c] = calloc(block, sizeof(float));

  double latency = 0;
  for (int k = 0; k < ns; k++) {
    Stage *s = &st[k];
    s->n_ports = lilv_plugin_get_num_ports(s->plugin);
    if (s->n_ports > MAX_PORTS) return 5;
    float mn[MAX_PORTS], mx[MAX_PORTS];
    lilv_plugin_get_port_ranges_float(s->plugin, mn, mx, s->ctl);
    s->inst = lilv_plugin_instantiate(s->plugin, rate, features);
    if (!s->inst) {
      fprintf(stderr, "instantiate failed on stage %d\n", k);
      return 3;
    }
    int nin = 0, nout = 0;
    s->ain[0] = s->ain[1] = s->ain[2] = s->ain[3] = s->aout[0] = s->aout[1] = -1;
    for (unsigned i = 0; i < s->n_ports; i++) {
      const LilvPort *port = lilv_plugin_get_port_by_index(s->plugin, i);
      s->is_input[i] = lilv_port_is_a(s->plugin, port, n_in);
      s->is_audio[i] = lilv_port_is_a(s->plugin, port, n_audio);
      s->is_ctl[i] = lilv_port_is_a(s->plugin, port, n_ctl);
      s->is_atom[i] = lilv_port_is_a(s->plugin, port, n_atom);
      if (s->is_ctl[i]) {
        if (isnan(s->ctl[i])) s->ctl[i] = 0;
        lilv_instance_connect_port(s->inst, i, &s->ctl[i]);
      } else if (s->is_atom[i]) {
        s->atom[i] = calloc(1, ATOM_CAP);
        lilv_instance_connect_port(s->inst, i, s->atom[i]);
      } else if (s->is_audio[i]) {
        if (s->is_input[i]) {
          if (nin < 4) s->ain[nin] = (int)i;
          nin++;
          lilv_instance_connect_port(s->inst, i, zero);
        } else {
          if (nout < 2) s->aout[nout] = (int)i;
          nout++;
          lilv_instance_connect_port(s->inst, i, junk);
        }
      } else {
        lilv_instance_connect_port(s->inst, i, NULL);
      }
    }
    for (int j = 0; j < n_set[k]; j++) s->ctl[port_index(s->plugin, port_sym[k][j])] = port_val[k][j];
    lilv_instance_activate(s->inst);
  }

  FILE *fin = fopen(argv[3], "rb"), *fout = fopen(argv[4], "wb"), *fmet = fopen(argv[5], "wb");
  if (!fin || !fout || !fmet) return perror("io"), 2;
  fseek(fin, 0, SEEK_END);
  long frames = ftell(fin) / (long)(2 * sizeof(float));
  fseek(fin, 0, SEEK_SET);
  float *inter = malloc(sizeof(float) * 2 * block);
  long total = preroll + frames;
  for (long pos = 0; pos < total; pos += block) {
    long n = total - pos < (long)block ? total - pos : (long)block;
    long sig0 = pos - preroll; /* first signal frame index of this block */
    memset(buf[0][0], 0, block * sizeof(float));
    memset(buf[0][1], 0, block * sizeof(float));
    if (sig0 + n > 0) {
      long skip = sig0 < 0 ? -sig0 : 0, take = n - skip;
      if (fread(inter, sizeof(float) * 2, (size_t)take, fin) != (size_t)take) return 6;
      for (long i = 0; i < take; i++) {
        buf[0][0][skip + i] = inter[2 * i];
        buf[0][1][skip + i] = inter[2 * i + 1];
      }
    }
    int cur = 0;
    for (int k = 0; k < ns; k++) {
      Stage *s = &st[k];
      float *in[2] = {buf[cur][0], buf[cur][1]}, *out[2] = {buf[1 - cur][0], buf[1 - cur][1]};
      if (s->gain_in != 1.0f)
        for (long i = 0; i < n; i++) in[0][i] *= s->gain_in, in[1][i] *= s->gain_in;
      if (s->ain[0] >= 0) lilv_instance_connect_port(s->inst, s->ain[0], in[0]);
      if (s->ain[1] >= 0) lilv_instance_connect_port(s->inst, s->ain[1], in[1]);
      if (s->aout[0] >= 0) lilv_instance_connect_port(s->inst, s->aout[0], out[0]);
      if (s->aout[1] >= 0) lilv_instance_connect_port(s->inst, s->aout[1], out[1]);
      reset_atoms(s, seq, chunk);
      lilv_instance_run(s->inst, (uint32_t)n);
      if (s->gain_out != 1.0f)
        for (long i = 0; i < n; i++) out[0][i] *= s->gain_out, out[1][i] *= s->gain_out;
      cur = 1 - cur;
    }
    if (sig0 >= 0) {
      for (long i = 0; i < n; i++) {
        inter[2 * i] = buf[cur][0][i];
        inter[2 * i + 1] = buf[cur][1][i];
      }
      fwrite(inter, sizeof(float) * 2, (size_t)n, fout);
      for (int m = 0; m < nm; m++) fwrite(&st[meter_stage[m]].ctl[meter_port[m]], sizeof(float), 1, fmet);
    }
  }
  for (int k = 0; k < ns; k++) {
    int li = port_index(st[k].plugin, "out_latency");
    if (li >= 0) latency += st[k].ctl[li];
  }
  printf("latency_frames %g\n", latency);
  if (fclose(fout) || fclose(fmet) || fflush(stdout)) return perror("io"), 2;
  /* Leave without closing the plugins: freeing them can wait for ever on their own
     background thread, and the system takes everything back. */
  _exit(0);
}
