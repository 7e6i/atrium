"""Image catalog shared by the node agent and the mesh hub."""

IMAGES = [
    {
        "id": "debian/13",
        "name": "Debian 13",
        "codename": "Trixie",
        "family": "Debian",
        "desc": "Current stable Debian. Great default for containers and VMs.",
        "kinds": ["container", "vm"],
        "accent": "#d70a53",
    },
    {
        "id": "debian/12",
        "name": "Debian 12",
        "codename": "Bookworm",
        "family": "Debian",
        "desc": "Previous stable Debian. Familiar and widely supported.",
        "kinds": ["container", "vm"],
        "accent": "#d70a53",
    },
    {
        "id": "ubuntu/24.04",
        "name": "Ubuntu 24.04 LTS",
        "codename": "Noble",
        "family": "Ubuntu",
        "desc": "Long-term support Ubuntu release.",
        "kinds": ["container", "vm"],
        "accent": "#e95420",
    },
    {
        "id": "ubuntu/26.04",
        "name": "Ubuntu 26.04 LTS",
        "codename": "Resolute",
        "family": "Ubuntu",
        "desc": "Newest Ubuntu LTS release.",
        "kinds": ["container", "vm"],
        "accent": "#e95420",
    },
    {
        "id": "alpine/3.23",
        "name": "Alpine 3.23",
        "codename": "latest stable",
        "family": "Alpine",
        "desc": "Tiny, fast and minimal. Ideal for lightweight system containers.",
        "kinds": ["container", "vm"],
        "accent": "#0d597f",
    },
    {
        "id": "alpine/3.22",
        "name": "Alpine 3.22",
        "codename": "stable",
        "family": "Alpine",
        "desc": "Small footprint and quick boot.",
        "kinds": ["container", "vm"],
        "accent": "#0d597f",
    },
]
IMAGE_BY_ID = {image["id"]: image for image in IMAGES}
