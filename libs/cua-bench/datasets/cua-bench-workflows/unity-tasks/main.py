"""Unity game engine workflow tasks for cua-bench."""

import shlex

import cua_bench as cb


@cb.tasks_config(split="train")
def load():
    """Define Unity workflow task variants."""
    tasks = [
        {
            "task_type": "create_project",
            "project_name": "MyFirstGame",
            "template": "3D",
            "description": "Create a new Unity 3D project called 'MyFirstGame' and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_cube",
            "project_name": "CubeDemo",
            "object_name": "Player",
            "description": "Create a new Unity project called 'CubeDemo', add a Cube GameObject renamed to 'Player', and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_script",
            "project_name": "ScriptDemo",
            "script_name": "PlayerController",
            "description": "Create a new Unity project called 'ScriptDemo', create a C# script named 'PlayerController', and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_scene",
            "project_name": "SceneDemo",
            "scene_name": "MainMenu",
            "description": "Create a new Unity project called 'SceneDemo', create a new scene called 'MainMenu', and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_ui",
            "project_name": "UIDemo",
            "text_content": "Hello World",
            "description": "Create a new Unity project called 'UIDemo', add a UI Canvas with a Text element saying 'Hello World', and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_scene_objects",
            "project_name": "GameWorld",
            "objects": ["Cube", "Sphere", "Plane"],
            "description": "Create a new Unity project called 'GameWorld', add a Cube, Sphere, and Plane to the scene, and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_project_2d",
            "project_name": "My2DGame",
            "template": "2D",
            "description": "Create a new Unity 2D project called 'My2DGame' and save it to ~/Desktop/UnityProjects/",
        },
        {
            "task_type": "create_with_settings",
            "project_name": "CUAGame",
            "company_name": "CUA Games",
            "description": "Create a new Unity project called 'CUAGame', set the Company Name to 'CUA Games' in Project Settings, and save it to ~/Desktop/UnityProjects/",
        },
    ]

    return [
        cb.Task(
            description=task["description"],
            metadata=task,
            computer={
                "provider": "native",
                "setup_config": {
                    # "os_type": "windows",
                    "os_type": "linux",
                    "width": 1920,
                    "height": 1080,
                },
            },
        )
        for task in tasks
    ]


@cb.setup_task(split="train")
async def start(task_cfg: cb.Task, session: cb.DesktopSession):
    """Set up Unity environment by installing Unity Hub."""
    await session.apps.unity.install(with_shortcut=True)


async def _holds(session: cb.DesktopSession, condition: str) -> bool:
    """Whether the shell ``condition`` holds in the (Linux) desktop."""
    result = await session.run_command(
        f"if {condition}; then echo YES; else echo NO; fi", check=False
    )
    answer = result["stdout"].strip()
    if answer not in ("YES", "NO"):
        raise RuntimeError(f"cannot check the project: {answer!r} {result['stderr']}")
    return answer == "YES"


@cb.evaluate_task(split="train")
async def evaluate(task_cfg: cb.Task, session: cb.DesktopSession) -> list[float]:
    """Evaluate if the Unity task was completed correctly."""
    task_type = task_cfg.metadata.get("task_type", "")
    project = f'"$HOME/Desktop/UnityProjects/{task_cfg.metadata["project_name"]}"'
    assets = f"{project}/Assets"

    async def in_scenes(text: str) -> bool:
        pattern = shlex.quote(text)
        return await _holds(session, f"grep -rqF --include='*.unity' -e {pattern} {assets}")

    async def any_asset(name: str) -> bool:
        return await _holds(session, f"find {assets} -name {shlex.quote(name)} | grep -q .")

    if not await _holds(session, f"[ -d {assets} ]"):
        return [0.0]

    # Base score for having the project created
    score = 0.5

    if task_type == "create_project":
        score = 1.0

    elif task_type == "create_project_2d":
        # 0 is 3D, 1 is 2D.
        settings = f"{project}/ProjectSettings/EditorSettings.asset"
        if await _holds(session, f"grep -q 'm_DefaultBehaviorMode: 1' {settings}"):
            score = 1.0

    elif task_type == "create_cube":
        if await any_asset("*.unity"):
            score = 0.75
            if await in_scenes(task_cfg.metadata["object_name"]):
                score = 1.0

    elif task_type == "create_script":
        if await _holds(session, f"[ -f {assets}/{task_cfg.metadata['script_name']}.cs ]"):
            score = 1.0
        elif await any_asset("*.cs"):
            score = 0.75

    elif task_type == "create_scene":
        if await any_asset(f"*{task_cfg.metadata['scene_name']}*.unity"):
            score = 1.0

    elif task_type == "create_ui":
        if await in_scenes("Canvas"):
            score = 0.85
            if await in_scenes(task_cfg.metadata["text_content"]):
                score = 1.0

    elif task_type == "create_scene_objects":
        objects = task_cfg.metadata["objects"]
        found = [await in_scenes(name) for name in objects]
        score = 0.5 + 0.5 * sum(found) / len(objects)

    elif task_type == "create_with_settings":
        company = shlex.quote(task_cfg.metadata["company_name"])
        settings = f"{project}/ProjectSettings/ProjectSettings.asset"
        if await _holds(session, f"grep -qF -e {company} {settings}"):
            score = 1.0

    return [score]


@cb.solve_task(split="train")
async def solve(task_cfg: cb.Task, session: cb.DesktopSession):
    """Oracle solution for Unity tasks."""
    raise NotImplementedError(
        "Unity tasks require complex UI interaction. "
        "Use this task for agent evaluation rather than oracle solving."
    )


if __name__ == "__main__":
    cb.interact(__file__)
