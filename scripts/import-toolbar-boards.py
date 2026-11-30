"""Extract the user-supplied three NDR concept boards into 30 toolbar atlases.

Usage: python scripts/import-toolbar-boards.py board1.webp board2.webp board3.webp
Requires Pillow and NumPy only for asset preparation; no runtime dependency.
The input artwork is not overwritten. Output is a transparent 320x32 atlas
for each style and a contrasting Classic variant. The source labels and
geometry remain recognizable; original theme assets are not replaced.
"""
from pathlib import Path
import argparse
import hashlib
import json
import numpy as np
from PIL import Image, ImageFilter

NAMES = [
    "Fluent", "Outline", "Filled", "Rounded", "Geometric", "Minimal",
    "Glossy", "Subtle Gradient", "Monochrome", "High Contrast",
    "Neon Line", "Soft Pastel", "Glassmorphism", "Skeuomorphic", "Pixel",
    "Duotone", "Metallic", "Ribbon", "Technical", "Accent Block",
    "Claymorphism", "Origami", "Holographic", "Stencil", "Isometric",
    "Cut Paper", "Sticker", "Blueprint", "Crystal", "Soft Shadow",
]
ORDER = ["back", "forward", "desktop", "documents", "pictures", "music",
         "downloads", "recyclebin", "favorites", "addpath"]

# Coordinates in the displayed reference sheets, scaled to their actual
# pixel dimensions. Each panel has exactly ten evenly spaced icon centers.
LAYOUTS = [
    (560, 700, [148,256,363,469,572], (24,255), (304,536), 23.8, 13.5),
    (1024,1447,[291,500,710,918,1126], (43,470), (553,982), 43.5, 30.5),
    (1024,1447,[290,496,705,915,1122], (42,470), (550,982), 43.5, 30.5),
]

def recover(im, cx, cy, halfw, halfh, style):
    x0,y0,x1,y1 = round(cx-halfw),round(cy-halfh),round(cx+halfw),round(cy+halfh)
    rgb=np.asarray(im.crop((x0,y0,x1,y1)),dtype=np.float32)
    h,w=rgb.shape[:2]
    # Median of the empty borders, per row; mild smoothing avoids WebP noise.
    strips=np.concatenate([rgb[:,:max(2,w//12)],rgb[:,-max(2,w//12):]],axis=1)
    row_bg=np.median(strips,axis=1)
    top=np.median(rgb[:max(2,h//10)],axis=(0,1))
    bot=np.median(rgb[-max(2,h//10):],axis=(0,1))
    bg=0.65*(top[None,:]+np.linspace(0,1,h)[:,None]*(bot-top)[None,:])+0.35*row_bg
    bg=bg[:,None,:]
    delta=np.max(np.abs(rgb-bg),axis=2)
    # Blueprint/technical drafting grids are background, not part of the
    # clickable icon. Retain the bright artwork and exclude the faint grid.
    lo,hi=(22,62) if style in (19,28) else ((4,45) if style in (11,23,29) else (9,35))
    alpha=np.clip((delta-lo)/(hi-lo),0,1)
    # Strip the outer panel edge while retaining internal holes.
    # Only strip the outermost edge: the source icon may be nearly full width.
    alpha[[0,-1],:]=0
    alpha[:,[0,-1]]=0
    # Unmatte antialiased fringe from the near-black original toolbar.
    safe=np.maximum(alpha[:,:,None],1/255)
    fg=np.clip((rgb-bg*(1-safe))/safe,0,255)
    rgba=np.concatenate([fg,alpha[:,:,None]*255],axis=2).round().astype(np.uint8)
    rgba[rgba[:,:,3]==0,:3]=0
    mask=Image.fromarray(rgba[:,:,3])
    bounds=mask.point(lambda a:255 if a>=22 else 0).getbbox()
    if not bounds: raise ValueError((style,cx,cy,"empty icon"))
    l,t,r,b=bounds
    # Keep antialias/glow fringe, without pulling neighboring icons in.
    l,t,r,b=max(0,l-1),max(0,t-1),min(w,r+1),min(h,b+1)
    art=Image.fromarray(rgba,"RGBA").crop((l,t,r,b))
    # The board is a reference, not a sprite sheet. Fit the recovered art
    # into 32px cells with a one-pixel transparent margin.
    if style==15:
        # Preserve pixel-art steps at the final size.
        filt=Image.Resampling.NEAREST
    else:
        filt=Image.Resampling.LANCZOS
    art.thumbnail((30,30),filt)
    if max(art.size)<26:
        scale=28/max(art.size)
        art=art.resize(tuple(max(1,round(n*scale)) for n in art.size),filt)
    tile=Image.new("RGBA",(32,32))
    tile.alpha_composite(art,((32-art.width)//2,(32-art.height)//2))
    return tile, [x0,y0,x1,y1],list(bounds)

def classic(tile):
    # Keep the design and colors, but make near-white monochrome glyphs
    # readable on the light skin. Colored objects get a faint dark rim.
    ar=np.array(tile).astype(np.float32)
    opaque=ar[:,:,3]>128
    rgb=ar[:,:,:3]
    lum=rgb @ np.array([.2126,.7152,.0722])
    chroma=rgb.max(axis=2)-rgb.min(axis=2)
    neutral=opaque & (chroma<48)
    if np.count_nonzero(neutral)>0.68*max(1,np.count_nonzero(opaque)) and np.median(lum[opaque])>135:
        # Reverse neutral lightness while keeping relative shading.
        rgb[:]=np.clip(230-rgb*.78,22,205)
        return Image.fromarray(ar.round().astype(np.uint8),"RGBA")
    # An understated outline improves the silhouette of pale colors.
    mask=tile.getchannel("A").filter(ImageFilter.MaxFilter(3))
    outline=Image.new("RGBA",tile.size,(44,51,60,0))
    outline.putalpha(mask.point(lambda a:round(a*.48)))
    outline.alpha_composite(tile)
    return outline

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("boards",nargs=3,type=Path)
    parser.add_argument("--output",type=Path,default=Path(__file__).resolve().parents[1]/"Resources/Skins/toolbar-sets")
    parser.add_argument("--preview",type=Path)
    args=parser.parse_args()
    out=args.output
    out.mkdir(parents=True,exist_ok=True)
    manifest={"schema":1,"cell":[32,32],"order":ORDER,"sources":[],"sets":[]}
    previews=[]
    for board_idx,path in enumerate(args.boards):
        im=Image.open(path).convert("RGB")
        refw,refh,ys,left,right,pitch,halfheight=LAYOUTS[board_idx]
        sx,sy=im.width/refw,im.height/refh
        manifest["sources"].append({"sha256":hashlib.sha256(path.read_bytes()).hexdigest(),"width":im.width,"height":im.height})
        for row,y in enumerate(ys):
            for col,span in enumerate([left,right]):
                n=board_idx*10+row*2+col+1
                dark=Image.new("RGBA",(320,32))
                light=Image.new("RGBA",(320,32))
                details=[]
                for i,cx in enumerate(np.linspace(*span,10)):
                    tile,crop,bounds=recover(im,cx*sx,y*sy,pitch*sx/2,halfheight*sy,n)
                    dark.alpha_composite(tile,(32*i,0))
                    light.alpha_composite(classic(tile),(32*i,0))
                    details.append({"name":ORDER[i],"source_crop":crop,"foreground_bounds":bounds})
                record={"id":n,"name":NAMES[n-1],"icons":details}
                for variant,atlas in [("dark",dark),("light",light)]:
                    p=out/f"{n:02d}-{variant}.png"
                    atlas.save(p,optimize=True)
                    record[variant+"_sha256"]=hashlib.sha256(p.read_bytes()).hexdigest()
                manifest["sets"].append(record)
                previews.append((dark,light))
    (out/"manifest.json").write_text(json.dumps(manifest,indent=2)+"\n",encoding="utf-8")
    if args.preview:
        from PIL import ImageDraw
        # Two side-by-side actual 32px previews, 30 rows, no rescaling.
        canvas=Image.new("RGB",(760,30*44+12),(31,36,43))
        draw=ImageDraw.Draw(canvas)
        for i,(dark,light) in enumerate(previews):
            y=i*44+8
            draw.text((6,y+10),f"{i+1:02d}",fill="white")
            canvas.paste(dark,(35,y),dark)
            draw.rectangle((385,y-2,744,y+33),fill=(237,237,237))
            canvas.paste(light,(401,y),light)
        args.preview.parent.mkdir(parents=True,exist_ok=True)
        canvas.save(args.preview)
    print(f"Imported {len(previews)} sets / {len(previews)*10} source icons, {len(previews)*2} transparent atlases.")
if __name__=="__main__":
    main()
