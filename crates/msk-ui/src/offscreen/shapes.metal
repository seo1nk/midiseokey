// Shades like gpui 0.3 (Apache-2.0), so that a video matches the window:
// distance fields for quads, Raph Levien's blurred rounded rectangles for glows.
#include <metal_stdlib>
using namespace metal;

struct Shape {
  float4 area;
  float4 shape;
  float4 radii;
  float4 around;
  float4 around_radii;
  float4 widths;
  float4 border;
  float4 top;
  float4 bottom;
  float end;
  float blur;
  uint oklab;
  uint kind;
  uint ink;
  uint unused[3];
};

struct Varying {
  float4 position [[position]];
  uint id [[flat]];
};

vertex Varying shape_vertex(uint corner [[vertex_id]], uint id [[instance_id]],
                            constant Shape *shapes [[buffer(0)]],
                            constant float2 &size [[buffer(1)]]) {
  float4 area = shapes[id].area;
  float2 at = float2(corner & 1u ? area.z : area.x, corner & 2u ? area.w : area.y);
  float2 unit = at / size * float2(2., -2.) + float2(-1., 1.);
  return {float4(unit, 0., 1.), id};
}

// Values run clockwise from the top left.
float corner_of(float2 from_center, float4 values) {
  return from_center.x < 0. ? (from_center.y < 0. ? values.x : values.w)
                            : (from_center.y < 0. ? values.y : values.z);
}

// Negative inside. `corner` runs from the center of the nearest corner's arc.
float rounded(float2 corner, float radius) {
  if (radius == 0.) {
    return max(corner.x, corner.y);
  }
  return length(max(float2(0.), corner)) + min(0., max(corner.x, corner.y)) - radius;
}

float distance_to(float2 position, float4 shape, float4 radii) {
  float2 half_size = shape.zw / 2.;
  float2 from_center = position - shape.xy - half_size;
  float radius = corner_of(from_center, radii);
  return rounded(fabs(from_center) - half_size + radius, radius);
}

float4 to_oklab(float4 color) {
  float3 c = pow(color.rgb, float3(2.2));
  float l = pow(0.4122214708 * c.r + 0.5363325363 * c.g + 0.0514459929 * c.b, 1. / 3.);
  float m = pow(0.2119034982 * c.r + 0.6806995451 * c.g + 0.1073969566 * c.b, 1. / 3.);
  float s = pow(0.0883024619 * c.r + 0.2817188376 * c.g + 0.6299787005 * c.b, 1. / 3.);
  return float4(0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
                1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
                0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s, color.a);
}

float4 from_oklab(float4 color) {
  float l = color.r + 0.3963377774 * color.g + 0.2158037573 * color.b;
  float m = color.r - 0.1055613458 * color.g - 0.0638541728 * color.b;
  float s = color.r - 0.0894841775 * color.g - 1.2914855480 * color.b;
  l = l * l * l;
  m = m * m * m;
  s = s * s * s;
  float3 c = float3(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
                    -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
                    -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s);
  return float4(pow(c, float3(1. / 2.2)), color.a);
}

// Ordered dither in [-1, 1] keeps dark gradients free of bands.
float dither(float2 position) {
  uint2 cell = uint2(position) & uint2(3u);
  uint z = cell.x ^ cell.y;
  uint threshold = ((z & 1u) << 3) | ((cell.y & 1u) << 2) | (z & 2u) | ((cell.y & 2u) >> 1);
  return (float(threshold) + 0.5) / 8. - 1.;
}

float4 fill_color(constant Shape &shape, float2 position) {
  if (shape.end == 0.) {
    return shape.top;
  }
  float t = saturate((position.y - shape.shape.y) / (shape.shape.w * shape.end));
  float4 color = shape.oklab != 0u
      ? from_oklab(mix(to_oklab(shape.top), to_oklab(shape.bottom), t))
      : mix(shape.top, shape.bottom, t);
  return color + dither(position) * float4(1., 1., 1., 1.5) / 255.;
}

float4 over(float4 below, float4 above) {
  float alpha = above.a + below.a * (1. - above.a);
  float3 color = above.rgb * above.a + below.rgb * below.a * (1. - above.a);
  return float4(color / (alpha == 0. ? 1. : alpha), alpha);
}

float4 quad_color(constant Shape &shape, float2 position) {
  float4 color = fill_color(shape, position);
  if (all(shape.radii == 0.) && all(shape.widths == 0.)) {
    return color;
  }
  float2 half_size = shape.shape.zw / 2.;
  float2 from_center = position - shape.shape.xy - half_size;
  float radius = corner_of(from_center, shape.radii);
  float2 width = float2(from_center.x < 0. ? shape.widths.w : shape.widths.y,
                        from_center.y < 0. ? shape.widths.x : shape.widths.z);
  // An absent border must not leave a soft edge behind.
  width = select(width, float2(-0.5), width == 0.);

  float2 to_edge = fabs(from_center) - half_size;
  float2 corner = to_edge + radius;
  float2 to_inner = to_edge + width;
  float outer = rounded(corner, radius);
  // Positive inside the border's inner edge.
  float inner;
  if (corner.x <= 0. || corner.y <= 0.) {
    inner = -max(to_inner.x, to_inner.y);
  } else if (to_inner.x > 0. || to_inner.y > 0.) {
    inner = -1.;
  } else if (width.x == width.y) {
    inner = -(outer + width.x);
  } else {
    float2 ellipse = max(float2(0.), float2(radius) - width);
    inner = (length(corner / ellipse) - 1.) * (ellipse.x + ellipse.y) * -0.5;
  }
  if (max(inner, outer) < 0.5) {
    float4 border = shape.border;
    border.a *= saturate(0.5 - inner);
    color = over(color, border);
  }
  color.a *= saturate(0.5 - outer);
  return color;
}

float erf7(float x) {
  x = clamp(x, -10., 10.) * (2. / sqrt(M_PI_F));
  float xx = x * x;
  x = x + (0.24295 + (0.03395 + 0.0104 * xx) * xx) * (x * xx);
  return x / sqrt(1. + x * x);
}

// https://raphlinus.github.io/graphics/2020/04/21/blurred-rounded-rects.html
float blurred(float2 from_center, float2 size, float radius, float sigma) {
  float s = max(sigma * sqrt(2.), 1e-6);
  float edge = min(size.x, size.y);
  float r0 = min(sqrt(radius * radius + 1.15 * 1.15 * s * s), 0.5 * edge);
  float r1 = min(sqrt(radius * radius + 4. * s * s), 0.5 * edge);
  float exponent = 2. * r1 / r0;

  float2 extent = 0.5 * size / s;
  float delta = 1.25 * s * (exp(-extent.x * extent.x) - exp(-extent.y * extent.y));
  float2 adjusted = float2(size.x + min(delta, 0.), size.y - max(delta, 0.));
  float scale = 0.5 * erf7(0.5 * (max(adjusted.x, adjusted.y) - 0.5 * radius) / s);

  float2 p0 = fabs(from_center) - (0.5 * adjusted - r1);
  float2 p1 = max(p0, 0.);
  float beyond = p1.x > 0. && p1.y > 0.
      ? pow(pow(p1.x, exponent) + pow(p1.y, exponent), 1. / exponent)
      : p1.x + p1.y;
  float d = beyond + min(max(p0.x, p0.y), 0.) - r1;
  return scale * (erf7((edge + d) / s) - erf7(d / s));
}

fragment float4 shape_fragment(Varying in [[stage_in]],
                               constant Shape *shapes [[buffer(0)]],
                               device const uchar *ink [[buffer(1)]]) {
  constant Shape &shape = shapes[in.id];
  float2 position = in.position.xy;
  if (shape.kind == 0u) {
    return quad_color(shape, position);
  }

  float4 color = shape.top;
  if (shape.kind == 4u) {
    // One byte for each pixel.
    uint2 at = uint2(position - shape.shape.xy);
    color.a *= float(ink[shape.ink + at.y * uint(shape.shape.z) + at.x]) / 255.;
    return color;
  }
  float2 half_size = shape.shape.zw / 2.;
  float2 from_center = position - shape.shape.xy - half_size;
  if (shape.kind == 3u) {
    float2 at = fabs(from_center) / half_size;
    float distance = (at.x + at.y - 1.) * half_size.x * half_size.y / length(half_size);
    color.a *= saturate(0.5 - distance);
    return color;
  }

  float alpha = shape.blur == 0.
      ? saturate(0.5 - distance_to(position, shape.shape, shape.radii))
      : blurred(from_center, shape.shape.zw, corner_of(from_center, shape.radii), shape.blur);
  if (shape.kind == 2u) {
    alpha = (1. - alpha) * saturate(0.5 - distance_to(position, shape.around, shape.around_radii));
  }
  color.a *= alpha;
  return color;
}
